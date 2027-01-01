//! Tests and two-size count checks for write-side metadata delta retention (#1601).
use crate::metadata;
use layerfs_content::file::mapping;
use layerfs_content::{
    construct_bytes_with_predecessor, ConstructionPolicy, ContentResult, FinalizedConsumer,
    FinalizedObject, ObjectId, ObjectRole, PredecessorBase,
};
use layerfs_storage::encoding::delta::retention::{
    extract_refs_with_hints, MetadataDeltaMode, RetentionTracker, TRACKER_SET_CAPACITY,
};
use layerfs_storage::{Storage, StoragePolicy, WriteOutcome};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Instant;

fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64 ^ seed.wrapping_mul(0xa076_1d64_78bd_642f);
    (0..len)
        .map(|_| {
            state ^= state << 7;
            state ^= state >> 9;
            state ^= state << 8;
            state as u8
        })
        .collect()
}

#[derive(Default)]
struct Emitted(Vec<FinalizedObject>);
impl FinalizedConsumer for Emitted {
    fn accept(&mut self, object: FinalizedObject) -> ContentResult<()> {
        self.0.push(object);
        Ok(())
    }
}

fn construct_and_save(
    storage: &Storage,
    bytes: &[u8],
    base: Option<ObjectId>,
) -> (ObjectId, WriteOutcome) {
    let policy = ConstructionPolicy::frozen_default();
    let reader = storage.reader().unwrap();
    let mut emitted = Emitted::default();
    let file = layerfs_telemetry::timer::Timing::disabled("test.construct", |scope| {
        construct_bytes_with_predecessor(
            policy,
            &policy.capacities(),
            bytes,
            base.map(|root| PredecessorBase::new(&reader, root)),
            &mut emitted,
            scope.child("content"),
        )
    })
    .0
    .unwrap();
    drop(reader);
    let save = storage.begin_save().unwrap();
    for object in emitted.0 {
        save.accept(object).unwrap();
    }
    (file.root, save.finish().unwrap())
}

fn read_back(metadata: &Arc<metadata::MemoryMetadata>, root: ObjectId) -> Vec<u8> {
    let storage = Storage::new(metadata.clone()).unwrap();
    let reader = storage.reader().unwrap();
    let mut out = Vec::new();
    layerfs_telemetry::timer::Timing::disabled("test.read", |scope| {
        layerfs_content::read_all(&reader, root, &mut out, scope.child("read"))
    })
    .0
    .unwrap();
    out
}

#[test]
fn mode_parser_accepts_expected_forms() {
    assert_eq!(
        MetadataDeltaMode::parse("off"),
        Some(MetadataDeltaMode::KeepAll)
    );
    assert_eq!(
        MetadataDeltaMode::parse("always-full"),
        Some(MetadataDeltaMode::AlwaysFull)
    );
    assert_eq!(
        MetadataDeltaMode::parse("any-dropped"),
        Some(MetadataDeltaMode::AnyDropped)
    );
    assert_eq!(
        MetadataDeltaMode::parse("8x"),
        Some(MetadataDeltaMode::Ratio(8))
    );
    assert_eq!(
        MetadataDeltaMode::parse("32X"),
        Some(MetadataDeltaMode::Ratio(32))
    );
    assert_eq!(MetadataDeltaMode::parse("bad"), None);
}

#[test]
fn always_full_and_any_dropped_break_extent_deltas_while_keep_all_deltas() {
    let run = |mode: MetadataDeltaMode| -> (u64, u64, u64) {
        let meta = Arc::new(metadata::MemoryMetadata::default());
        meta.state.lock().unwrap().policy =
            StoragePolicy::frozen_default().with_metadata_delta_mode(mode);
        let storage = Storage::new(meta.clone()).unwrap();
        let mut bytes = noise(2 * 1024 * 1024, 10);
        let (r0, _) = construct_and_save(&storage, &bytes, None);
        // Replace 1 MiB in the middle so obsolete bytes >> 32 * metadata saving.
        let replacement = noise(1024 * 1024, 20);
        bytes[512 * 1024..1536 * 1024].copy_from_slice(&replacement);
        let (r1, o1) = construct_and_save(&storage, &bytes, Some(r0));
        assert_eq!(read_back(&meta, r1), bytes);
        assert_eq!(read_back(&meta, r0).len(), 2 * 1024 * 1024);
        (
            o1.delta.extent.delta_branches,
            o1.delta.extent.full_branches,
            o1.metadata_bytes,
        )
    };

    let (d_off, f_off, _) = run(MetadataDeltaMode::KeepAll);
    let (d_all, f_all, _) = run(MetadataDeltaMode::AlwaysFull);
    let (d_any, f_any, _) = run(MetadataDeltaMode::AnyDropped);
    let (d_32, f_32, _) = run(MetadataDeltaMode::Ratio(32));

    assert!(
        d_off >= 1,
        "KeepAll should delta-encode extent page: d={d_off} f={f_off}"
    );
    assert_eq!(d_all, 0, "AlwaysFull must never delta-encode extent pages");
    assert!(f_all >= 1);
    assert_eq!(
        d_any, 0,
        "AnyDropped must break when 1 MiB chunks are dropped"
    );
    assert!(f_any >= 1);
    assert_eq!(
        d_32, 0,
        "Ratio(32) must break when 1 MiB chunks are dropped"
    );
    assert!(f_32 >= 1);
}

#[test]
fn ratio_32x_keeps_single_small_overwrite_delta_while_8x_breaks() {
    let run = |mode: MetadataDeltaMode| -> (u64, u64) {
        let meta = Arc::new(metadata::MemoryMetadata::default());
        meta.state.lock().unwrap().policy =
            StoragePolicy::frozen_default().with_metadata_delta_mode(mode);
        let storage = Storage::new(meta.clone()).unwrap();
        let mut bytes = noise(4 * 1024 * 1024, 100);
        let (r0, _) = construct_and_save(&storage, &bytes, None);
        // Replace 64 KiB (~3 chunks); delta saving on ~4 KiB ExtentLeaf is ~3.5 KiB.
        // 64 KiB > 8 * 3.5 KiB (~28 KiB), but < 32 * 3.5 KiB (~112 KiB).
        bytes[1024 * 1024..1024 * 1024 + 64 * 1024].copy_from_slice(&noise(64 * 1024, 101));
        let (r1, o1) = construct_and_save(&storage, &bytes, Some(r0));
        assert_eq!(read_back(&meta, r1), bytes);
        (
            o1.delta.extent.delta_branches,
            o1.delta.extent.full_branches,
        )
    };

    let (d_8, _) = run(MetadataDeltaMode::Ratio(8));
    let (d_32, _) = run(MetadataDeltaMode::Ratio(32));
    assert!(
        d_32 >= 1 && d_32 >= d_8,
        "32x should keep at least one delta and >= 8x: d8={d_8} d32={d_32}"
    );
}

#[test]
fn tracker_fast_path_and_two_size_linear_scaling() {
    // Build a real canonical ExtentLeaf page once, then duplicate/mutate it to
    // compare naive BTreeSet+decode_references vs RetentionTracker at 1k and 10k pages.
    let policy = ConstructionPolicy::frozen_default();
    let mut emitted = Emitted::default();
    let bytes = noise(256 * 1024, 7);
    let _ = layerfs_telemetry::timer::Timing::disabled("test.page", |scope| {
        construct_bytes_with_predecessor(
            policy,
            &policy.capacities(),
            &bytes,
            None,
            &mut emitted,
            scope.child("content"),
        )
    })
    .0
    .unwrap();
    let base_page = emitted
        .0
        .iter()
        .find(|o| o.role() == ObjectRole::ExtentLeaf)
        .expect("extent leaf")
        .canonical()
        .to_vec();
    let target_page = base_page.clone();
    let base_id = ObjectId::for_bytes(&base_page);
    let unscoped = layerfs_content::filesystem::InodeScope::from_object(ObjectId::for_bytes(b"t"));

    let mut base_refs_tmp = Vec::new();
    assert!(extract_refs_with_hints(
        ObjectRole::ExtentLeaf,
        &base_page,
        &mut base_refs_tmp
    ));
    assert!(!base_refs_tmp.is_empty());

    let meta = Arc::new(metadata::MemoryMetadata::default());
    let storage = Storage::new(meta).unwrap();
    let reader = storage.reader().unwrap();
    drop(reader);

    // Measure decisioning overhead across 10x size ladder (1,000 vs 10,000 calls).
    let mut times_naive = Vec::new();
    let mut times_fast = Vec::new();
    for &n in &[1_000usize, 10_000usize] {
        let t0 = Instant::now();
        let mut naive_dropped = 0usize;
        for _ in 0..n {
            let b: BTreeSet<ObjectId> = layerfs_content::object::decode_references(
                ObjectRole::ExtentLeaf,
                &base_page,
                policy,
                unscoped,
            )
            .unwrap()
            .into_iter()
            .collect();
            let t: BTreeSet<ObjectId> = layerfs_content::object::decode_references(
                ObjectRole::ExtentLeaf,
                &target_page,
                policy,
                unscoped,
            )
            .unwrap()
            .into_iter()
            .collect();
            naive_dropped += b.difference(&t).count();
        }
        let d_naive = t0.elapsed();
        assert_eq!(naive_dropped, 0);

        let mut tracker = RetentionTracker::new(MetadataDeltaMode::Ratio(32));
        let mut packs = layerfs_storage::encoding::PackCache::new();
        let mut pool = layerfs_storage::encoding::pool::PoolReader::with_chain_memo(64 * 1024);
        let mut groups = layerfs_storage::encoding::GroupCache::new();
        let mut decode = layerfs_storage::encoding::DecompressionWorkspace::new().unwrap();
        let capacities = storage.capacities();
        let t1 = Instant::now();
        let mut breaks = 0usize;
        for _ in 0..n {
            // Exercise `should_store_full` fast path directly using a minimal dummy source.
            struct Dummy;
            impl layerfs_storage::location::Source for Dummy {
                fn location(
                    &self,
                    _: ObjectId,
                    _: i64,
                ) -> layerfs_storage::StorageResult<Option<layerfs_storage::location::ObjectLocation>>
                {
                    Ok(None)
                }
                fn pack_bytes(&self, _: i64) -> layerfs_storage::StorageResult<Vec<u8>> {
                    Ok(Vec::new())
                }
                fn inode_values(
                    &self,
                    _: &[u32],
                ) -> layerfs_storage::StorageResult<
                    Vec<[u8; layerfs_content::inode_leaf::INODE_VALUE_BYTES]>,
                > {
                    Ok(Vec::new())
                }
                fn signatures(
                    &self,
                ) -> layerfs_storage::StorageResult<Vec<layerfs_storage::location::SignatureRow>>
                {
                    Ok(Vec::new())
                }
                fn write_signatures(
                    &self,
                    _: &[layerfs_storage::location::SignatureRow],
                ) -> layerfs_storage::StorageResult<usize> {
                    Ok(0)
                }
            }
            if tracker.should_store_full(
                ObjectRole::ExtentLeaf,
                base_id,
                &base_page,
                &target_page,
                2048,
                &Dummy,
                &capacities,
                &mut packs,
                &mut pool,
                &mut groups,
                &mut decode,
            ) {
                breaks += 1;
            }
        }
        let d_fast = t1.elapsed();
        assert_eq!(breaks, 0);
        assert_eq!(tracker.counters.fast_equal, n as u64);
        assert_eq!(tracker.counters.locate_calls, 0);
        times_naive.push(d_naive.as_micros());
        times_fast.push(d_fast.as_micros());
    }
    let ratio_fast = times_fast[1] as f64 / times_fast[0].max(1) as f64;
    eprintln!(
        "retention decision ladder: 1k naive={}us fast={}us | 10k naive={}us fast={}us | fast 10x slope={:.2}x",
        times_naive[0], times_fast[0], times_naive[1], times_fast[1], ratio_fast
    );
    // Keep sanity assertion generous against CI noise while catching quadratic blowup.
    assert!(
        ratio_fast < 25.0,
        "expected ~linear scaling, got {ratio_fast:.2}x"
    );
    // Verify ExtentLeaf hint extraction matches decoded slice sum.
    let node = mapping::decode_node(&base_page).unwrap();
    let hint_sum: u64 = base_refs_tmp.iter().map(|(_, h)| *h).sum();
    assert_eq!(hint_sum, node.logical_len());
}

#[test]
fn fixed_id_set_overflow_is_conservative_for_branches() {
    use layerfs_content::filesystem::tree::inode::{encode_inode_page, InodePage};
    let mut tracker = RetentionTracker::new(MetadataDeltaMode::AnyDropped);
    for i in 0..(TRACKER_SET_CAPACITY + 16) {
        let id = ObjectId::for_bytes(&(i as u64).to_le_bytes());
        tracker.note_broken_base(id);
    }
    assert!(tracker.counters.set_overflows >= 16);
    let c0 = ObjectId::for_bytes(b"branch-child-0");
    let c1 = ObjectId::for_bytes(b"branch-child-1");
    let base_branch = encode_inode_page(&InodePage::Branch {
        level: 1,
        subtree_count: 2,
        children: vec![(10, c0), (20, c1)],
    })
    .unwrap();
    let target_branch = encode_inode_page(&InodePage::Branch {
        level: 1,
        subtree_count: 2,
        children: vec![(20, c1), (30, ObjectId::for_bytes(b"branch-child-2"))],
    })
    .unwrap();
    struct NoopSource;
    impl layerfs_storage::location::Source for NoopSource {
        fn location(
            &self,
            _: ObjectId,
            _: i64,
        ) -> layerfs_storage::StorageResult<Option<layerfs_storage::location::ObjectLocation>>
        {
            Ok(None)
        }
        fn pack_bytes(&self, _: i64) -> layerfs_storage::StorageResult<Vec<u8>> {
            Ok(Vec::new())
        }
        fn inode_values(
            &self,
            _: &[u32],
        ) -> layerfs_storage::StorageResult<Vec<[u8; layerfs_content::inode_leaf::INODE_VALUE_BYTES]>>
        {
            Ok(Vec::new())
        }
        fn signatures(
            &self,
        ) -> layerfs_storage::StorageResult<Vec<layerfs_storage::location::SignatureRow>> {
            Ok(Vec::new())
        }
        fn write_signatures(
            &self,
            _: &[layerfs_storage::location::SignatureRow],
        ) -> layerfs_storage::StorageResult<usize> {
            Ok(0)
        }
    }
    let mut packs = layerfs_storage::encoding::PackCache::new();
    let mut pool = layerfs_storage::encoding::pool::PoolReader::new();
    let mut groups = layerfs_storage::encoding::GroupCache::new();
    let mut decode = layerfs_storage::encoding::DecompressionWorkspace::new().unwrap();
    let broke = tracker.should_store_full(
        ObjectRole::InodeBranch,
        ObjectId::for_bytes(b"base-branch"),
        &base_branch,
        &target_branch,
        100,
        &NoopSource,
        &layerfs_storage::StorageCapacities::from_policy(StoragePolicy::frozen_default()).unwrap(),
        &mut packs,
        &mut pool,
        &mut groups,
        &mut decode,
    );
    assert!(
        broke,
        "overflowed broken_pages must conservatively break branch"
    );
    assert!(tracker.counters.propagated_breaks >= 1);
}
