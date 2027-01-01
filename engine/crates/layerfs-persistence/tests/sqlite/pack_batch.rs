//! #1957: batched monolithic SQLite pack body reads (`PackPersistence::read_packs`)
//! reduce statement count from N+1 to 2 (per descriptor page) while preserving
//! exact ordering, deduplication, authentication, budget enforcement, corruption
//! refusals, and unit-layout behavior.
use crate::support;
use layerfs_content::{FinalizedObject, ObjectRole};
use layerfs_history::HistoryCatalogConfig;
use layerfs_persistence::{
    PersistenceConfig, SqliteHandles, SqlitePackLayout, SqlitePersistenceProfile,
};
use layerfs_storage::{policy, port::*, Storage, StoragePolicy};
use std::collections::BTreeSet;
use std::path::Path;

fn normal_config(path: impl AsRef<Path>) -> PersistenceConfig {
    PersistenceConfig::sqlite(path.as_ref()).with_sqlite_profile(SqlitePersistenceProfile::Normal)
}

fn history_config() -> HistoryCatalogConfig {
    HistoryCatalogConfig {
        binding_key: b"pack-batch".to_vec(),
        cursor_key: [57; 32],
        incarnation: 1,
    }
}

fn payload(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x1957;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

fn save_distinct_packs(
    h: &SqliteHandles,
    count: usize,
    payload_len: usize,
    seed_base: u64,
) -> Vec<(i64, FinalizedObject)> {
    let storage = Storage::new(h.storage.clone()).unwrap();
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let bytes = payload(seed_base + i as u64, payload_len);
        let object = FinalizedObject::new(
            ObjectRole::FileState,
            layerfs_content::object::codec::encode_bytes_object(&bytes).unwrap(),
        )
        .unwrap();
        let save = storage.begin_save().unwrap();
        save.accept(object.clone()).unwrap();
        save.finish().unwrap();
        let mut locations = Vec::new();
        h.storage.locate(&[object.id()], &mut locations).unwrap();
        assert_eq!(locations.len(), 1);
        out.push((locations[0].pack.pack_id, object));
    }
    out
}

#[test]
fn monolithic_read_packs_batches_8_and_256_packs_into_two_statements() {
    let t = support::Temp::new("pack-batch-counts");
    let h = SqliteHandles::create(
        normal_config(t.join("db")),
        StoragePolicy::frozen_default(),
        &history_config(),
    )
    .unwrap();
    let saved = save_distinct_packs(&h, 256, 2048, 1);
    let all_ids: Vec<i64> = saved.iter().map(|(id, _)| *id).collect();
    assert_eq!(all_ids.iter().copied().collect::<BTreeSet<_>>().len(), 256);

    // 8 packs: 1 descriptor query + 1 batched body query = 2 statements (was 9).
    let ids8: Vec<i64> = all_ids[..8].iter().copied().rev().collect();
    let before8 = h.diagnostics().unwrap();
    let mut packs8 = Vec::new();
    h.storage.read_packs(&ids8, &mut packs8).unwrap();
    let after8 = h.diagnostics().unwrap();
    assert_eq!(packs8.len(), 8);
    assert_eq!(
        after8.statements - before8.statements,
        2,
        "8 monolithic packs must read in 2 statements"
    );
    assert_eq!(after8.fullscan_steps - before8.fullscan_steps, 0);
    assert_eq!(after8.sorts - before8.sorts, 0);
    assert_eq!(after8.autoindex_rows - before8.autoindex_rows, 0);
    // Ascending pack_id order regardless of input order.
    let expected8: Vec<i64> = all_ids[..8].to_vec();
    let actual8: Vec<i64> = packs8.iter().map(|p| p.info().pack_id).collect();
    assert_eq!(actual8, expected8);

    // 256 packs: 1 descriptor query + 1 batched body query = 2 statements (was 257).
    let before256 = h.diagnostics().unwrap();
    let mut packs256 = Vec::new();
    h.storage.read_packs(&all_ids, &mut packs256).unwrap();
    let after256 = h.diagnostics().unwrap();
    assert_eq!(packs256.len(), 256);
    assert_eq!(
        after256.statements - before256.statements,
        2,
        "256 monolithic packs must read in 2 statements"
    );
    assert_eq!(after256.fullscan_steps - before256.fullscan_steps, 0);
    assert_eq!(after256.sorts - before256.sorts, 0);
    assert_eq!(after256.autoindex_rows - before256.autoindex_rows, 0);

    // Verify exact byte parity against individual singleton reads.
    for (id, pack) in all_ids.iter().zip(&packs256) {
        assert_eq!(pack.info().pack_id, *id);
        let mut single = Vec::new();
        h.storage.read_packs(&[*id], &mut single).unwrap();
        assert_eq!(single.len(), 1);
        assert_eq!(pack.info(), single[0].info());
        assert_eq!(pack.body(), single[0].body());
    }
}

#[test]
fn monolithic_read_packs_deduplicates_rejects_missing_malformed_and_over_budget() {
    let t = support::Temp::new("pack-batch-errors");
    let db_path = t.join("db");
    let h = SqliteHandles::create(
        normal_config(&db_path),
        StoragePolicy::frozen_default(),
        &history_config(),
    )
    .unwrap();
    let saved = save_distinct_packs(&h, 4, 1024, 100);
    let ids: Vec<i64> = saved.iter().map(|(id, _)| *id).collect();

    // Empty input succeeds with zero statements.
    let before_empty = h.diagnostics().unwrap();
    let mut empty = Vec::new();
    h.storage.read_packs(&[], &mut empty).unwrap();
    assert!(empty.is_empty());
    assert_eq!(
        h.diagnostics().unwrap().statements - before_empty.statements,
        0
    );

    // Invalid (<= 0) and over-READ_OBJECT_LIMIT inputs rejected as Malformed with 0 statements.
    let before_bad = h.diagnostics().unwrap();
    assert_eq!(
        h.storage.read_packs(&[0], &mut Vec::new()),
        Err(PersistenceError::Malformed)
    );
    assert_eq!(
        h.storage.read_packs(&[-5], &mut Vec::new()),
        Err(PersistenceError::Malformed)
    );
    let too_many = vec![ids[0]; policy::READ_OBJECT_LIMIT + 1];
    assert_eq!(
        h.storage.read_packs(&too_many, &mut Vec::new()),
        Err(PersistenceError::Malformed)
    );
    assert_eq!(
        h.diagnostics().unwrap().statements - before_bad.statements,
        0
    );

    // Duplicate IDs deduplicated and sorted ascending.
    let mut dedup = Vec::new();
    h.storage
        .read_packs(&[ids[2], ids[0], ids[2], ids[1], ids[0]], &mut dedup)
        .unwrap();
    let got: Vec<i64> = dedup.iter().map(|p| p.info().pack_id).collect();
    assert_eq!(got, vec![ids[0], ids[1], ids[2]]);

    // Missing ID refused before body acquisition (1 descriptor statement only).
    let before_missing = h.diagnostics().unwrap();
    assert_eq!(
        h.storage.read_packs(&[ids[0], i64::MAX], &mut Vec::new()),
        Err(PersistenceError::Missing)
    );
    assert_eq!(
        h.diagnostics().unwrap().statements - before_missing.statements,
        1
    );

    // Over-budget batch rejected before body acquisition (dependency budget check).
    // Locate all objects from each save wave so every generated pack counts toward the budget.
    let storage = Storage::new(h.storage.clone()).unwrap();
    let mut big_seen = BTreeSet::new();
    let mut big_ids = Vec::new();
    let mut total_bytes = 0usize;
    let mut seq = 0u64;
    while total_bytes <= policy::DEPENDENCY_PACK_CACHE_BYTES {
        let save = storage.begin_save().unwrap();
        let mut wave_objs = Vec::with_capacity(8);
        for _ in 0..8 {
            seq += 1;
            let bytes = payload(10_000 + seq, 120 * 1024);
            let object = FinalizedObject::new(
                ObjectRole::WholeFile,
                layerfs_content::file::encode_whole_file_payload(&bytes).unwrap(),
            )
            .unwrap();
            wave_objs.push(object.id());
            save.accept(object).unwrap();
        }
        save.finish().unwrap();
        let mut locs = Vec::new();
        h.storage.locate(&wave_objs, &mut locs).unwrap();
        for loc in locs {
            if big_seen.insert(loc.pack.pack_id) {
                big_ids.push(loc.pack.pack_id);
                total_bytes += loc.pack.length;
            }
        }
    }
    let before_budget = h.diagnostics().unwrap();
    assert_eq!(
        h.storage.read_packs(&big_ids, &mut Vec::new()),
        Err(PersistenceError::Refused {
            status: "Capacity".to_owned()
        })
    );
    assert_eq!(
        h.diagnostics().unwrap().statements - before_budget.statements,
        1,
        "over-budget batch must stop after descriptor pass"
    );

    // Corrupt body length and digest on disk via raw SQLite (restoring immutability triggers).
    drop(storage);
    drop(h);
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let triggers: Vec<(String, String)> = {
        let mut stmt = conn
            .prepare("SELECT name, sql FROM sqlite_master WHERE type='trigger' AND tbl_name='pack'")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    for (name, _) in &triggers {
        conn.execute(&format!("DROP TRIGGER \"{name}\""), [])
            .unwrap();
    }
    conn.execute_batch("PRAGMA ignore_check_constraints = ON;")
        .unwrap();
    // Wrong-length BLOB on ids[0] and bit-flipped same-length body on ids[2].
    conn.execute("UPDATE pack SET body = X'00' WHERE pack_id = ?1", [ids[0]])
        .unwrap();
    let mut body2: Vec<u8> = conn
        .query_row("SELECT body FROM pack WHERE pack_id = ?1", [ids[2]], |r| {
            r.get(0)
        })
        .unwrap();
    body2[0] ^= 0xff;
    conn.execute(
        "UPDATE pack SET body = ?1 WHERE pack_id = ?2",
        rusqlite::params![body2, ids[2]],
    )
    .unwrap();
    for (_, sql) in &triggers {
        conn.execute_batch(sql).unwrap();
    }
    drop(conn);
    let reopened =
        SqliteHandles::open_read_only(normal_config(&db_path), b"pack-batch", [57; 32]).unwrap();
    // Corrupt pack first in batch AND corrupt pack after a healthy pack (mid-batch failure).
    for batch in [&[ids[0], ids[3]][..], &[ids[1], ids[2]][..]] {
        assert_eq!(
            reopened.storage.read_packs(batch, &mut Vec::new()),
            Err(PersistenceError::Malformed),
            "corrupt batch {batch:?} must fail with Malformed"
        );
    }
    // Healthy packs ids[1] and ids[3] still read cleanly together.
    let mut healthy = Vec::new();
    reopened
        .storage
        .read_packs(&[ids[3], ids[1]], &mut healthy)
        .unwrap();
    assert_eq!(healthy.len(), 2);
    assert_eq!(healthy[0].info().pack_id, ids[1]);
    assert_eq!(healthy[1].info().pack_id, ids[3]);
}

#[test]
fn unit_layout_read_packs_remains_on_units_whole_path() {
    for layout in [
        SqlitePackLayout::GroupRows,
        SqlitePackLayout::GroupRowsIndexed,
    ] {
        let t = support::Temp::new("pack-batch-units");
        let h = SqliteHandles::create(
            normal_config(t.join("db")).with_sqlite_pack_layout(layout),
            StoragePolicy::frozen_default(),
            &history_config(),
        )
        .unwrap();
        let saved = save_distinct_packs(&h, 6, 4096, 500);
        let ids: Vec<i64> = saved.iter().map(|(id, _)| *id).collect();
        // Reverse order with duplicates to verify sorting & deduplication on unit layout too.
        let mut query: Vec<i64> = ids.iter().copied().rev().collect();
        query.push(ids[2]);
        query.push(ids[0]);
        let mut packs = Vec::new();
        h.storage.read_packs(&query, &mut packs).unwrap();
        assert_eq!(packs.len(), 6);
        for (expected_id, pack) in ids.iter().zip(&packs) {
            assert_eq!(pack.info().pack_id, *expected_id);
            let mut single = Vec::new();
            h.storage.read_packs(&[*expected_id], &mut single).unwrap();
            assert_eq!(pack.info(), single[0].info());
            assert_eq!(pack.body(), single[0].body());
        }
    }
}

#[test]
fn randomized_pack_subsets_match_singleton_reads_across_orders_and_duplicates() {
    let t = support::Temp::new("pack-batch-random");
    let h = SqliteHandles::create(
        normal_config(t.join("db")),
        StoragePolicy::frozen_default(),
        &history_config(),
    )
    .unwrap();
    let saved = save_distinct_packs(&h, 48, 3072, 9000);
    let ids: Vec<i64> = saved.iter().map(|(id, _)| *id).collect();

    // Precompute authoritative singleton reference map.
    let mut reference = std::collections::BTreeMap::new();
    for &id in &ids {
        let mut single = Vec::new();
        h.storage.read_packs(&[id], &mut single).unwrap();
        reference.insert(id, single.pop().unwrap());
    }

    // 40 deterministic randomized subsets with shuffling, duplicates, and varying cardinalities.
    let mut rng = 0x5719_2027_u64;
    let mut next_u64 = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    for _ in 0..40 {
        let len = (next_u64() % 40) as usize + 1;
        let mut query = Vec::with_capacity(len);
        for _ in 0..len {
            let pick = (next_u64() as usize) % ids.len();
            query.push(ids[pick]);
        }
        let expected_ids: Vec<i64> = query
            .iter()
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let before = h.diagnostics().unwrap();
        let mut got = Vec::new();
        h.storage.read_packs(&query, &mut got).unwrap();
        let after = h.diagnostics().unwrap();
        assert_eq!(after.statements - before.statements, 2);
        assert_eq!(after.fullscan_steps - before.fullscan_steps, 0);
        assert_eq!(after.sorts - before.sorts, 0);
        assert_eq!(got.len(), expected_ids.len());
        for (expected_id, pack) in expected_ids.iter().zip(&got) {
            let ref_pack = &reference[expected_id];
            assert_eq!(pack.info(), ref_pack.info());
            assert_eq!(pack.body(), ref_pack.body());
        }
    }
}
