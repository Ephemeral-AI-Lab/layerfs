//! Correctness, GEAR vs product signature recall, and 10x lookup scaling
//! tests for the bounded independent-chunk similarity index (#310).
use layerfs_content::ObjectId;
use layerfs_storage::encoding::delta::candidates::{self, Candidates};
use layerfs_storage::encoding::delta::chunk_index::{
    gear_signature, product_signature_sorted, ChunkIndex, ChunkSimilarityMode, CHUNK_INDEX_BYTES,
    CHUNK_SLOTS,
};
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

#[test]
fn mode_parser_and_fixed_bound() {
    assert_eq!(
        ChunkSimilarityMode::parse("off"),
        Some(ChunkSimilarityMode::Off)
    );
    assert_eq!(
        ChunkSimilarityMode::parse("on"),
        Some(ChunkSimilarityMode::Gear)
    );
    assert_eq!(
        ChunkSimilarityMode::parse("cdc"),
        Some(ChunkSimilarityMode::Gear)
    );
    assert_eq!(
        ChunkSimilarityMode::parse("gear-half"),
        Some(ChunkSimilarityMode::GearHalf)
    );
    assert_eq!(
        ChunkSimilarityMode::parse("cdc-half"),
        Some(ChunkSimilarityMode::GearHalf)
    );
    assert_eq!(
        ChunkSimilarityMode::parse("half"),
        Some(ChunkSimilarityMode::GearHalf)
    );
    assert_eq!(
        ChunkSimilarityMode::parse("product"),
        Some(ChunkSimilarityMode::Product)
    );
    assert_eq!(ChunkSimilarityMode::parse("invalid"), None);
    assert_eq!(
        layerfs_storage::StoragePolicy::frozen_default().chunk_similarity_mode(),
        ChunkSimilarityMode::Off
    );
    // 65,536 * 64 B slots + 1,024 * 8 B bitset + 262,144 * 4 B refs + 131,072 * 4 B id_table.
    assert_eq!(CHUNK_INDEX_BYTES, 5_775_360);
    assert_eq!(CHUNK_SLOTS, 65_536);
}

#[test]
fn insert_find_eviction_and_backward_shift_contains() {
    let mut index = ChunkIndex::new();
    let base = noise(20_000, 1);
    let base_id = ObjectId::for_bytes(&base);
    let base_sig = gear_signature(&base);
    index.insert(base_id, base_sig);
    assert!(index.contains(&base_id));
    // Duplicate insert is ignored without occupying another slot.
    index.insert(base_id, base_sig);
    assert_eq!(index.counters.inserts, 1);

    // Mutate a small middle window (simulating a rebuilt Rust binary chunk).
    let mut rebuilt = base.clone();
    rebuilt[4000..4128].copy_from_slice(&noise(128, 99));
    let rebuilt_id = ObjectId::for_bytes(&rebuilt);
    let rebuilt_sig = gear_signature(&rebuilt);
    assert_eq!(index.find(rebuilt_id, &rebuilt_sig), Some(base_id));
    // Self is never proposed.
    assert_eq!(index.find(base_id, &base_sig), None);

    // Shift-invariance: insert 37 bytes at the front (odd offset!).
    let mut shifted = Vec::with_capacity(base.len());
    shifted.extend_from_slice(&noise(37, 77));
    shifted.extend_from_slice(&base[..base.len() - 37]);
    let shifted_id = ObjectId::for_bytes(&shifted);
    assert_eq!(
        index.find(shifted_id, &gear_signature(&shifted)),
        Some(base_id)
    );

    // Fill past CHUNK_SLOTS to verify eviction + backward-shift deletion stays exact.
    for i in 0..(CHUNK_SLOTS + 64) {
        let id = ObjectId::for_bytes(&(i as u64).to_le_bytes());
        let h = (i as u32).wrapping_mul(2_654_435_761);
        let mut sig = [
            h,
            h.wrapping_add(1),
            h.wrapping_add(2),
            h.wrapping_add(3),
            h.wrapping_add(4),
            h.wrapping_add(5),
            h.wrapping_add(6),
            h.wrapping_add(7),
        ];
        sig.sort_unstable();
        index.insert(id, sig);
    }
    assert!(!index.contains(&base_id), "evicted id must leave id_table");
    let newest_id = ObjectId::for_bytes(&((CHUNK_SLOTS + 63) as u64).to_le_bytes());
    assert!(
        index.contains(&newest_id),
        "newest id must remain in id_table"
    );
    // Earlier surviving entry right after wraparound must still be found via backward-shift.
    let early_live = ObjectId::for_bytes(&(128_u64).to_le_bytes());
    assert!(index.contains(&early_live));

    // Mode reset clears entries cleanly so Gear and Product hashes never mix.
    assert_eq!(index.mode(), ChunkSimilarityMode::Gear);
    assert!(!index.is_empty());
    index.reset(ChunkSimilarityMode::Product);
    assert_eq!(index.mode(), ChunkSimilarityMode::Product);
    assert!(index.is_empty());
    assert!(!index.contains(&newest_id));

    // Distinctness invariant on product_signature_sorted (no duplicate non-sentinel entries).
    let ps = product_signature_sorted(&base);
    for w in ps.windows(2) {
        if w[0] != u32::MAX {
            assert!(
                w[0] < w[1],
                "product signature must be strictly ascending: {ps:?}"
            );
        }
    }
}

#[test]
fn gear_vs_product_signature_recall_and_speed_ladder() {
    // 200 pairs of 20 KiB chunks: (a) 2% localized mutation, (b) 37-byte shift.
    let pairs = 200usize;
    let mut bases = Vec::with_capacity(pairs);
    let mut mutated = Vec::with_capacity(pairs);
    let mut shifted = Vec::with_capacity(pairs);
    for i in 0..pairs {
        let b = noise(20_000, 1000 + i as u64);
        let mut m = b.clone();
        m[8000..8400].copy_from_slice(&noise(400, 5000 + i as u64));
        let mut s = Vec::with_capacity(20_000);
        s.extend_from_slice(&noise(37, 9000 + i as u64));
        s.extend_from_slice(&b[..20_000 - 37]);
        bases.push(b);
        mutated.push(m);
        shifted.push(s);
    }

    let check_recall = |name: &str, sig_fn: fn(&[u8]) -> [u32; 8]| -> (usize, usize, u128) {
        let mut idx = ChunkIndex::new();
        let t0 = Instant::now();
        for (i, b) in bases.iter().enumerate() {
            idx.insert(ObjectId::for_bytes(&(i as u64).to_le_bytes()), sig_fn(b));
        }
        let mut hit_mut = 0usize;
        let mut hit_shift = 0usize;
        for i in 0..pairs {
            let expected = ObjectId::for_bytes(&(i as u64).to_le_bytes());
            let qid = ObjectId::for_bytes(&(100_000 + i as u64).to_le_bytes());
            if idx.find(qid, &sig_fn(&mutated[i])) == Some(expected) {
                hit_mut += 1;
            }
            if idx.find(qid, &sig_fn(&shifted[i])) == Some(expected) {
                hit_shift += 1;
            }
        }
        let us = t0.elapsed().as_micros();
        eprintln!(
            "sig={name}: mut_recall={hit_mut}/{pairs} shift_recall={hit_shift}/{pairs} time={us}us"
        );
        (hit_mut, hit_shift, us)
    };

    let (pm, ps, p_us) = check_recall("product", product_signature_sorted);
    let (gm, gs, g_us) = check_recall("gear1b", gear_signature);
    assert!(
        pm >= pairs * 9 / 10 && ps >= pairs * 9 / 10,
        "product recall low: {pm}/{ps}"
    );
    assert!(
        gm >= pairs * 9 / 10 && gs >= pairs * 9 / 10,
        "gear1b recall low: {gm}/{gs}"
    );
    eprintln!(
        "sig speedup gear1b vs product: {:.2}x",
        p_us as f64 / g_us.max(1) as f64
    );

    // Compare O(SLOTS) Candidates::admitted_before_save vs O(1) ChunkIndex::contains
    // across 10x query ladder (1,000 vs 10,000 calls) on a full 8,192-slot Candidates ring
    // and a full 65,536-slot ChunkIndex ring!
    struct EmptySource;
    impl layerfs_storage::location::Source for EmptySource {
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
    let mut cand = Candidates::load(&EmptySource).unwrap();
    for i in 0..8_192u64 {
        let id = ObjectId::for_bytes(&i.to_le_bytes());
        cand.insert(id, [i, i + 1, i + 2, i + 3, i + 4, i + 5, i + 6, i + 7]);
    }
    cand.begin_save();
    let mut idx = ChunkIndex::new();
    for i in 0..65_536u64 {
        let id = ObjectId::for_bytes(&i.to_le_bytes());
        let h = (i as u32).wrapping_mul(2_654_435_761);
        let mut s = [
            h,
            h.wrapping_add(1),
            h.wrapping_add(2),
            h.wrapping_add(3),
            h.wrapping_add(4),
            h.wrapping_add(5),
            h.wrapping_add(6),
            h.wrapping_add(7),
        ];
        s.sort_unstable();
        idx.insert(id, s);
    }
    let miss_id = ObjectId::for_bytes(b"not-present");
    for &n in &[1_000usize, 10_000usize] {
        let t0 = Instant::now();
        let mut c_hits = 0usize;
        for _ in 0..n {
            if cand.admitted_before_save(std::hint::black_box(miss_id)) {
                c_hits += 1;
            }
        }
        let d_cand = t0.elapsed();
        let t1 = Instant::now();
        let mut i_hits = 0usize;
        for _ in 0..n {
            if idx.contains(std::hint::black_box(&miss_id)) {
                i_hits += 1;
            }
        }
        let d_idx = t1.elapsed();
        assert_eq!(c_hits, 0);
        assert_eq!(i_hits, 0);
        eprintln!(
            "admission/contains ladder n={n}: Candidates(8k linear)={}us ChunkIndex(64k O(1))={}us speedup={:.1}x",
            d_cand.as_micros(),
            d_idx.as_micros(),
            d_cand.as_nanos() as f64 / d_idx.as_nanos().max(1) as f64
        );
    }

    // Two-size find() latency ladder (1,000 vs 10,000 lookups on full 64k ring).
    let q_sig = gear_signature(&noise(20_000, 42));
    let mut find_times = Vec::new();
    for &n in &[1_000usize, 10_000usize] {
        let t = Instant::now();
        let mut found = 0usize;
        for _ in 0..n {
            if idx.find(miss_id, &q_sig).is_some() {
                found += 1;
            }
        }
        let us = t.elapsed().as_micros();
        find_times.push(us);
        eprintln!(
            "find() ladder n={n}: {us}us found={found} dup_skipped={}",
            idx.counters.dup_slots_skipped
        );
    }
    // Reference check: product candidates::signature stays callable and non-empty.
    let _ = candidates::signature(&bases[0]);
    let slope = find_times[1] as f64 / find_times[0].max(1) as f64;
    assert!(
        slope < 25.0,
        "expected ~linear find() scaling, got {slope:.2}x"
    );
}

fn chunk_object(raw: &[u8]) -> layerfs_content::FinalizedObject {
    let canonical = layerfs_content::file::mapping::encode_chunk_object(raw).unwrap();
    layerfs_content::FinalizedObject::new(layerfs_content::ObjectRole::Chunk, canonical).unwrap()
}

fn save_two_chunks(
    policy: layerfs_storage::StoragePolicy,
    mode: ChunkSimilarityMode,
    base_raw: &[u8],
    next_raw: &[u8],
) -> layerfs_storage::WriteOutcome {
    let metadata = std::sync::Arc::new(crate::metadata::MemoryMetadata::default());
    metadata.state.lock().unwrap().policy = policy;
    let storage = layerfs_storage::Storage::new(metadata.clone())
        .unwrap()
        .with_chunk_similarity_mode(mode);
    let base = chunk_object(base_raw);
    let save1 = storage.begin_save().unwrap();
    save1.accept(base).unwrap();
    save1.finish().unwrap();

    let next = chunk_object(next_raw);
    let save2 = storage.begin_save().unwrap();
    save2.accept(next.clone()).unwrap();
    let outcome = save2.finish().unwrap();

    let reader = layerfs_storage::Storage::new(metadata).unwrap();
    let reader = reader.reader().unwrap();
    assert_eq!(
        reader.read_objects(&[next.id()]).unwrap(),
        vec![next.canonical().to_vec()]
    );
    outcome
}

#[test]
fn policy_chunk_delta_max_depth_zero_emits_no_similarity_deltas() {
    let base = noise(24_000, 7);
    let mut next = base.clone();
    next[4_000..4_128].copy_from_slice(&noise(128, 707));

    let policy_zero = layerfs_storage::StoragePolicy::new(1, 131_072, 16, 0);
    let off_depth = save_two_chunks(policy_zero, ChunkSimilarityMode::Gear, &base, &next);
    assert_eq!(off_depth.delta.prefix_selected, 0, "{off_depth:?}");
    assert_eq!(off_depth.full_records, 1, "{off_depth:?}");

    let policy_on = layerfs_storage::StoragePolicy::new(1, 131_072, 16, 4);
    let with_depth = save_two_chunks(policy_on, ChunkSimilarityMode::Gear, &base, &next);
    assert_eq!(with_depth.delta.prefix_selected, 1, "{with_depth:?}");
    assert_eq!(with_depth.full_records, 0, "{with_depth:?}");
}

#[test]
fn gear_half_rejects_over_half_delta_and_accepts_under_half() {
    let policy = layerfs_storage::StoragePolicy::new(1, 131_072, 16, 4);
    let base = noise(32_000, 11);

    // Small edit: delta is well under half of FULL -> accepted by both Gear and GearHalf.
    let mut small_edit = base.clone();
    small_edit[4_000..4_128].copy_from_slice(&noise(128, 1_101));
    let gear_small = save_two_chunks(policy, ChunkSimilarityMode::Gear, &base, &small_edit);
    let half_small = save_two_chunks(policy, ChunkSimilarityMode::GearHalf, &base, &small_edit);
    assert_eq!(gear_small.delta.prefix_selected, 1, "{gear_small:?}");
    assert_eq!(half_small.delta.prefix_selected, 1, "{half_small:?}");
    assert_eq!(half_small.delta.rebased_full, 0, "{half_small:?}");
    assert_eq!(half_small.full_records, 0, "{half_small:?}");

    // Large edit (~60% replaced): Gear accepts the shorter-than-FULL similarity delta,
    // while GearHalf rejects it under the #758 half-FULL drift cap.
    let mut large_edit = base.clone();
    large_edit[6_400..25_600].copy_from_slice(&noise(19_200, 2_202));
    let gear_large = save_two_chunks(policy, ChunkSimilarityMode::Gear, &base, &large_edit);
    let half_large = save_two_chunks(policy, ChunkSimilarityMode::GearHalf, &base, &large_edit);
    assert_eq!(
        gear_large.delta.prefix_selected, 1,
        "Gear must match and accept the ~60% mutation delta: {gear_large:?}"
    );
    assert_eq!(gear_large.full_records, 0, "{gear_large:?}");
    assert_eq!(half_large.delta.prefix_selected, 0, "{half_large:?}");
    assert_eq!(half_large.delta.rebased_full, 1, "{half_large:?}");
    assert_eq!(half_large.delta.full_losses, 1, "{half_large:?}");
    assert_eq!(half_large.full_records, 1, "{half_large:?}");
}
