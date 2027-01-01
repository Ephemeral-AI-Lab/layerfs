//! Tests and two-size count checks for write-side metadata delta retention (#1601).
use crate::metadata;
use crate::versions::construct_version;
use layerfs_content::file::mapping;
use layerfs_content::{
    ConstructionPolicy, ContentResult, FinalizedConsumer, FinalizedObject, ObjectId, ObjectRole,
    PredecessorBase,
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
        construct_version(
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
    assert_eq!(d_8, 0, "8x should break 64 KiB overwrite delta: d8={d_8}");
    assert!(
        d_32 >= 1,
        "32x should keep depth-1 64 KiB overwrite delta: d8={d_8} d32={d_32}"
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
        construct_version(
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
            if tracker
                .should_store_full(
                    ObjectRole::ExtentLeaf,
                    base_id,
                    &base_page,
                    &target_page,
                    2048,
                    1,
                    &Dummy,
                    &capacities,
                    &mut packs,
                    &mut pool,
                    &mut groups,
                    &mut decode,
                )
                .unwrap()
            {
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
    let broke = tracker
        .should_store_full(
            ObjectRole::InodeBranch,
            ObjectId::for_bytes(b"base-branch"),
            &base_branch,
            &target_branch,
            100,
            1,
            &NoopSource,
            &layerfs_storage::StorageCapacities::from_policy(StoragePolicy::frozen_default())
                .unwrap(),
            &mut packs,
            &mut pool,
            &mut groups,
            &mut decode,
        )
        .unwrap();
    assert!(
        broke,
        "overflowed broken_pages must conservatively break branch"
    );
    assert!(tracker.counters.propagated_breaks >= 1);

    let mut ratio_tracker = RetentionTracker::new(MetadataDeltaMode::Ratio(32));
    for i in 0..(TRACKER_SET_CAPACITY + 16) {
        let id = ObjectId::for_bytes(&format!("ratio-broken-{i}").into_bytes());
        ratio_tracker.note_broken_base(id);
    }
    assert!(ratio_tracker.counters.set_overflows >= 16);
    let ratio_broke = ratio_tracker
        .should_store_full(
            ObjectRole::InodeBranch,
            ObjectId::for_bytes(b"base-branch"),
            &base_branch,
            &target_branch,
            100,
            1,
            &NoopSource,
            &layerfs_storage::StorageCapacities::from_policy(StoragePolicy::frozen_default())
                .unwrap(),
            &mut packs,
            &mut pool,
            &mut groups,
            &mut decode,
        )
        .unwrap();
    assert!(
        ratio_broke,
        "overflowed broken_pages under Ratio(32) must conservatively break branch"
    );
    assert!(ratio_tracker.counters.propagated_breaks >= 1);
}

#[test]
fn ratio_32x_breaks_repeated_64k_overwrites_within_three_steps() {
    let keep_meta = Arc::new(metadata::MemoryMetadata::default());
    keep_meta.state.lock().unwrap().policy =
        StoragePolicy::frozen_default().with_metadata_delta_mode(MetadataDeltaMode::KeepAll);
    let keep_storage = Storage::new(keep_meta.clone()).unwrap();

    let ratio_meta = Arc::new(metadata::MemoryMetadata::default());
    ratio_meta.state.lock().unwrap().policy =
        StoragePolicy::frozen_default().with_metadata_delta_mode(MetadataDeltaMode::Ratio(32));
    let ratio_storage = Storage::new(ratio_meta.clone()).unwrap();

    let mut bytes = noise(4 * 1024 * 1024, 200);
    let (mut keep_prev, _) = construct_and_save(&keep_storage, &bytes, None);
    let (mut ratio_prev, _) = construct_and_save(&ratio_storage, &bytes, None);

    let mut ratio_outcomes = Vec::new();
    for step in 1..=4u64 {
        bytes[1024 * 1024..1024 * 1024 + 64 * 1024].copy_from_slice(&noise(64 * 1024, 200 + step));
        let (kr, ko) = construct_and_save(&keep_storage, &bytes, Some(keep_prev));
        keep_prev = kr;
        assert!(
            ko.delta.extent.delta_branches >= 1,
            "KeepAll step {step} should keep delta chain: {:?}",
            ko.delta.extent
        );
        assert_eq!(
            ko.delta.extent.full_branches, 0,
            "KeepAll step {step} should not reset extent branch to FULL: {:?}",
            ko.delta.extent
        );

        let (rr, ro) = construct_and_save(&ratio_storage, &bytes, Some(ratio_prev));
        ratio_prev = rr;
        ratio_outcomes.push(ro);
    }

    assert!(
        ratio_outcomes[0].delta.extent.delta_branches >= 1,
        "depth-1 64 KiB overwrite should stay delta: {:?}",
        ratio_outcomes[0].delta.extent
    );
    let broke_within_three = [1, 2].into_iter().any(|idx| {
        ratio_outcomes[idx].delta.extent.delta_branches == 0
            && ratio_outcomes[idx].delta.extent.full_branches >= 1
    });
    assert!(
        broke_within_three,
        "Ratio(32) must break repeated 64 KiB overwrite to FULL within steps 2..=3: step2={:?} step3={:?}",
        ratio_outcomes[1].delta.extent, ratio_outcomes[2].delta.extent
    );
    assert_eq!(read_back(&keep_meta, keep_prev), bytes);
    assert_eq!(read_back(&ratio_meta, ratio_prev), bytes);
}

#[test]
fn storage_policy_equality_ignores_unpersisted_metadata_delta_mode() {
    let base = StoragePolicy::frozen_default();
    let opt = base.with_metadata_delta_mode(MetadataDeltaMode::Ratio(32));
    assert_eq!(base, opt);
    assert_eq!(opt.metadata_delta_mode(), MetadataDeltaMode::Ratio(32));
    assert_eq!(base.metadata_delta_mode(), MetadataDeltaMode::KeepAll);
    assert_ne!(base, base.with_metadata_depth(4));
}

#[test]
fn unreadable_file_state_breaks_conservatively() {
    use layerfs_content::filesystem::tree::inode::{encode_inode_page, InodePage};
    use layerfs_content::inode_leaf::{InodeKind, InodeMetadata, InodeValue};
    use layerfs_storage::location::ObjectLocation;

    struct CorruptFileStateSource {
        loc: ObjectLocation,
    }
    impl layerfs_storage::location::Source for CorruptFileStateSource {
        fn location(
            &self,
            id: ObjectId,
            _: i64,
        ) -> layerfs_storage::StorageResult<Option<ObjectLocation>> {
            Ok((id == self.loc.object_id).then_some(self.loc))
        }
        fn pack_bytes(&self, _: i64) -> layerfs_storage::StorageResult<Vec<u8>> {
            Err(layerfs_storage::StorageError::Integrity("unreadable pack"))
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

    let dropped_fs = ObjectId::for_bytes(b"corrupt-filestate");
    let kept_fs = ObjectId::for_bytes(b"kept-filestate");
    let shared_attr = ObjectId::for_bytes(b"shared-attr-root");
    let val = |root: ObjectId| InodeValue {
        kind: InodeKind::RegularFile,
        namespace_ref_count: 1,
        content_root: root,
        metadata_root: InodeMetadata::Root(shared_attr),
    };
    let base_leaf = encode_inode_page(&InodePage::Leaf {
        entries: vec![(1, val(dropped_fs)), (2, val(kept_fs))],
    })
    .unwrap();
    let target_leaf = encode_inode_page(&InodePage::Leaf {
        entries: vec![(2, val(kept_fs)), (3, val(ObjectId::for_bytes(b"new-fs")))],
    })
    .unwrap();
    let source = CorruptFileStateSource {
        loc: ObjectLocation {
            object_id: dropped_fs,
            role: ObjectRole::FileState,
            canonical_length: 60,
            pack_id: 1,
            group_number: 0,
            record_number: 0,
            base: None,
        },
    };
    let mut tracker = RetentionTracker::new(MetadataDeltaMode::Ratio(32));
    let mut packs = layerfs_storage::encoding::PackCache::new();
    let mut pool = layerfs_storage::encoding::pool::PoolReader::new();
    let mut groups = layerfs_storage::encoding::GroupCache::new();
    let mut decode = layerfs_storage::encoding::DecompressionWorkspace::new().unwrap();
    let broke = tracker
        .should_store_full(
            ObjectRole::InodeLeaf,
            ObjectId::for_bytes(b"base-inode-leaf"),
            &base_leaf,
            &target_leaf,
            1_000,
            1,
            &source,
            &layerfs_storage::StorageCapacities::from_policy(StoragePolicy::frozen_default())
                .unwrap(),
            &mut packs,
            &mut pool,
            &mut groups,
            &mut decode,
        )
        .unwrap();
    assert!(broke, "unreadable FileState must fail conservative to FULL");
    assert_eq!(tracker.counters.dropped_breaks, 1);

    struct BusySource {
        loc: ObjectLocation,
    }
    impl layerfs_storage::location::Source for BusySource {
        fn location(
            &self,
            id: ObjectId,
            _: i64,
        ) -> layerfs_storage::StorageResult<Option<layerfs_storage::location::ObjectLocation>>
        {
            Ok((id == self.loc.object_id).then_some(self.loc))
        }
        fn pack_bytes(&self, _: i64) -> layerfs_storage::StorageResult<Vec<u8>> {
            Err(layerfs_storage::StorageError::Busy)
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
    let busy_source = BusySource { loc: source.loc };
    let err = tracker
        .should_store_full(
            ObjectRole::InodeLeaf,
            ObjectId::for_bytes(b"base-inode-leaf"),
            &base_leaf,
            &target_leaf,
            1_000,
            1,
            &busy_source,
            &layerfs_storage::StorageCapacities::from_policy(StoragePolicy::frozen_default())
                .unwrap(),
            &mut packs,
            &mut pool,
            &mut groups,
            &mut decode,
        )
        .expect_err("call-level Busy error must propagate unchanged");
    assert!(matches!(err, layerfs_storage::StorageError::Busy));
}

#[test]
fn non_retention_full_break_propagates_to_parent_branch() {
    use layerfs_content::filesystem::tree::inode::{encode_inode_page, InodePage};
    let meta = Arc::new(metadata::MemoryMetadata::default());
    meta.state.lock().unwrap().policy = StoragePolicy::frozen_default()
        .with_metadata_depth(0)
        .with_metadata_delta_mode(MetadataDeltaMode::Ratio(32));
    let storage = Storage::new(meta.clone()).unwrap();
    let mut bytes = noise(4 * 1024 * 1024, 300);
    let (r0, _) = construct_and_save(&storage, &bytes, None);
    bytes[1024 * 1024..1024 * 1024 + 64 * 1024].copy_from_slice(&noise(64 * 1024, 301));
    let (r1, o1) = construct_and_save(&storage, &bytes, Some(r0));
    assert_eq!(o1.delta.extent.delta_branches, 0);
    assert!(o1.delta.extent.full_branches >= 1);
    assert_eq!(read_back(&meta, r1), bytes);
    // Direct tracker propagation check: broken child breaks parent branch even if kept.
    let child0 = ObjectId::for_bytes(b"child-broken");
    let child1 = ObjectId::for_bytes(b"child-kept");
    let base_branch = encode_inode_page(&InodePage::Branch {
        level: 1,
        subtree_count: 2,
        children: vec![(1, child0), (2, child1)],
    })
    .unwrap();
    let target_branch = encode_inode_page(&InodePage::Branch {
        level: 1,
        subtree_count: 2,
        children: vec![(2, child1), (3, ObjectId::for_bytes(b"child-new"))],
    })
    .unwrap();
    let mut tracker = RetentionTracker::new(MetadataDeltaMode::Ratio(32));
    tracker.note_broken_base(child0);
    struct Empty;
    impl layerfs_storage::location::Source for Empty {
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
    let broke = tracker
        .should_store_full(
            ObjectRole::InodeBranch,
            ObjectId::for_bytes(b"parent-branch"),
            &base_branch,
            &target_branch,
            100_000,
            1,
            &Empty,
            &layerfs_storage::StorageCapacities::from_policy(StoragePolicy::frozen_default())
                .unwrap(),
            &mut packs,
            &mut pool,
            &mut groups,
            &mut decode,
        )
        .unwrap();
    assert!(broke);
    assert_eq!(tracker.counters.propagated_breaks, 1);

    // Production Save propagation check: an InodeLeaf whose delta is rejected as
    // non-worthwhile (no retention byte trigger) propagates to its parent InodeBranch
    // under Ratio(1_000_000), while KeepAll delta-encodes the parent InodeBranch.
    use layerfs_content::filesystem::tree::attribute::portable::PortableMetadata;
    use layerfs_content::inode_leaf::{InodeKind, InodeMetadata, InodeValue};
    use layerfs_content::AdvisoryPredecessors;

    let make_val = |tag: u64| InodeValue {
        kind: InodeKind::RegularFile,
        namespace_ref_count: 1,
        content_root: ObjectId::for_bytes(&tag.to_le_bytes()),
        metadata_root: InodeMetadata::Inline(PortableMetadata {
            mode: 0o644,
            mtime_seconds: 1_700_000_000 + tag as i64,
            mtime_nanoseconds: 0,
        }),
    };
    // leaf_a_root (depth 0) -> leaf_a0 (depth 1) -> leaf_a1 (depth_capped FULL under metadata_depth=1),
    // while branch0 (depth 0) -> branch1 stays eligible for delta under metadata_depth=1.
    let leaf_a_root = FinalizedObject::new(
        ObjectRole::InodeLeaf,
        encode_inode_page(&InodePage::Leaf {
            entries: (1..=32u64).map(|i| (i, make_val(i))).collect(),
        })
        .unwrap(),
    )
    .unwrap();
    let leaf_a0 = FinalizedObject::new(
        ObjectRole::InodeLeaf,
        encode_inode_page(&InodePage::Leaf {
            entries: (1..=32u64)
                .map(|i| (i, make_val(if i == 1 { 5000 } else { i })))
                .collect(),
        })
        .unwrap(),
    )
    .unwrap()
    .with_predecessors(AdvisoryPredecessors::explicit(leaf_a_root.id()).unwrap());
    let leaf_a1 = FinalizedObject::new(
        ObjectRole::InodeLeaf,
        encode_inode_page(&InodePage::Leaf {
            entries: (1..=32u64)
                .map(|i| (i, make_val(if i == 2 { 10_000 } else { i })))
                .collect(),
        })
        .unwrap(),
    )
    .unwrap()
    .with_predecessors(AdvisoryPredecessors::explicit(leaf_a0.id()).unwrap());
    let siblings: Vec<FinalizedObject> = (1..=16u64)
        .map(|s| {
            let base = 100 * s;
            FinalizedObject::new(
                ObjectRole::InodeLeaf,
                encode_inode_page(&InodePage::Leaf {
                    entries: vec![(base, make_val(base))],
                })
                .unwrap(),
            )
            .unwrap()
        })
        .collect();
    let mut children0 = vec![(32u64, leaf_a0.id())];
    let mut children1 = vec![(32u64, leaf_a1.id())];
    for (idx, sib) in siblings.iter().enumerate() {
        let key = 100 * (idx as u64 + 1);
        children0.push((key, sib.id()));
        children1.push((key, sib.id()));
    }
    let branch0 = FinalizedObject::new(
        ObjectRole::InodeBranch,
        encode_inode_page(&InodePage::Branch {
            level: 1,
            subtree_count: 48,
            children: children0,
        })
        .unwrap(),
    )
    .unwrap();
    let branch1 = FinalizedObject::new(
        ObjectRole::InodeBranch,
        encode_inode_page(&InodePage::Branch {
            level: 1,
            subtree_count: 48,
            children: children1,
        })
        .unwrap(),
    )
    .unwrap()
    .with_predecessors(AdvisoryPredecessors::explicit(branch0.id()).unwrap());

    let run_save = |mode: MetadataDeltaMode| {
        let m = Arc::new(metadata::MemoryMetadata::default());
        m.state.lock().unwrap().policy = StoragePolicy::frozen_default().with_metadata_depth(1);
        let setup = Storage::new(m.clone()).unwrap();
        let sr = setup.begin_save().unwrap();
        sr.accept(leaf_a_root.clone()).unwrap();
        sr.finish().unwrap();

        let s0 = setup.begin_save().unwrap();
        s0.accept(leaf_a0.clone()).unwrap();
        for sib in &siblings {
            s0.accept(sib.clone()).unwrap();
        }
        s0.accept(branch0.clone()).unwrap();
        let o0 = s0.finish().unwrap();
        assert_eq!(o0.pool.delta_leaves, 1, "leaf_a0 must be at depth 1");
        drop(setup);

        m.state.lock().unwrap().policy = StoragePolicy::frozen_default()
            .with_metadata_depth(1)
            .with_metadata_delta_mode(mode);
        let st = Storage::new(m).unwrap();
        let s1 = st.begin_save().unwrap();
        s1.accept(leaf_a1.clone()).unwrap();
        s1.accept(branch1.clone()).unwrap();
        s1.finish().unwrap()
    };

    let keep_out = run_save(MetadataDeltaMode::KeepAll);
    assert_eq!(
        keep_out.pool.delta_leaves, 0,
        "leaf_a1 must fall back to FULL"
    );
    assert_eq!(
        keep_out.delta.branch.delta_branches, 1,
        "KeepAll keeps branch delta"
    );

    let ratio_out = run_save(MetadataDeltaMode::Ratio(1_000_000));
    assert_eq!(
        ratio_out.pool.delta_leaves, 0,
        "leaf_a1 must fall back to FULL"
    );
    assert_eq!(
        ratio_out.delta.branch.delta_branches, 0,
        "Ratio(1_000_000) must propagate leaf_a0 break to parent InodeBranch: {:?}",
        ratio_out.delta.branch
    );
    assert_eq!(ratio_out.delta.branch.full_branches, 1);
}
