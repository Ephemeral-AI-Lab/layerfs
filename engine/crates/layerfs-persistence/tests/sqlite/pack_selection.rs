//! Real SQLite offset reads preserve the whole-pack digest and exact bytes.
use crate::support;
use layerfs_content::{FinalizedObject, ObjectRole};
use layerfs_history::HistoryCatalogConfig;
use layerfs_persistence::{PersistenceConfig, SqliteHandles, SqlitePersistenceProfile};
use layerfs_storage::{location::PackInfo, port::*, Storage, StoragePolicy};

struct Plan(PackReadChoice);
impl PackReadPlan for Plan {
    fn select(&mut self, _: PackInfo, _: &[u8]) -> Result<PackReadChoice, PersistenceError> {
        Ok(self.0.clone())
    }
}
#[test]
fn sqlite_selected_ranges_scan_once_close_and_match_the_full_body() {
    let t = support::Temp::new("pack-selection");
    let h = SqliteHandles::create(
        PersistenceConfig::sqlite(t.join("db"))
            .with_sqlite_profile(SqlitePersistenceProfile::Normal),
        StoragePolicy::frozen_default(),
        &HistoryCatalogConfig {
            binding_key: b"pack-selection".to_vec(),
            cursor_key: [21; 32],
            incarnation: 1,
        },
    )
    .unwrap();
    let mut random = 871_321u64;
    let bytes: Vec<_> = (0..32_000)
        .map(|_| {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            random as u8
        })
        .collect();
    let object = FinalizedObject::new(
        ObjectRole::FileState,
        layerfs_content::object::codec::encode_bytes_object(&bytes).unwrap(),
    )
    .unwrap();
    let storage = Storage::new(h.storage.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    save.accept(object.clone()).unwrap();
    save.finish().unwrap();
    let mut locations = Vec::new();
    h.storage.locate(&[object.id()], &mut locations).unwrap();
    let id = locations[0].pack.pack_id;
    let mut packs = Vec::new();
    h.storage.read_packs(&[id], &mut packs).unwrap();
    let body = packs[0].body();
    assert!(body.len() > 5000);
    let range = PackRange {
        offset: 4900,
        length: 100,
    };
    let before = h.diagnostics().unwrap();
    let selected = h
        .storage
        .read_pack_selection(id, &mut Plan(PackReadChoice::Ranges(vec![range])))
        .unwrap();
    let PersistedPackRead::Ranges(selected) = selected else {
        panic!("range strategy changed")
    };
    assert_eq!(selected.info(), packs[0].info());
    assert_eq!(
        selected.ranges()[0].1,
        body[range.offset..range.offset + range.length]
    );
    let work = h.diagnostics().unwrap();
    assert_eq!(work.blob_open_calls - before.blob_open_calls, 1);
    assert_eq!(work.blob_close_calls - before.blob_close_calls, 1);
    assert_eq!(
        work.blob_requested_bytes - before.blob_requested_bytes,
        body.len() as u64
    );
    assert_eq!(
        work.blob_read_bytes - before.blob_read_bytes,
        body.len() as u64
    );
    let before = h.diagnostics().unwrap();
    let scoped = h
        .storage
        .read_scoped_pack(id, &mut Plan(PackReadChoice::Ranges(vec![range])))
        .unwrap();
    let AcquiredPackRead::Units(scoped) = scoped else {
        panic!("scoped strategy changed")
    };
    assert_eq!(
        scoped.ranges()[0].1,
        body[range.offset..range.offset + range.length]
    );
    let header = layerfs_storage::pack::layout::parse_header(body).unwrap();
    let directory = header.body_offset;
    // A sized directory (#352 F-027 item 1): the control area and one 16-byte
    // entry per group, with no reserved slot.
    assert_eq!(directory, 24 + 16 * header.group_count);
    assert_eq!(scoped.prefix().len(), directory);
    let acquired = directory + range.length;
    assert_eq!(scoped.acquired_bytes(), acquired);
    let work = h.diagnostics().unwrap();
    assert_eq!(work.blob_open_calls - before.blob_open_calls, 1);
    assert_eq!(work.blob_close_calls - before.blob_close_calls, 1);
    assert_eq!(
        work.blob_read_bytes - before.blob_read_bytes,
        acquired as u64
    );
    assert_eq!(work.blob_read_calls - before.blob_read_calls, 3);
    assert!(acquired < body.len() / 2);
    for field in [0, 8, 12, 16, 20] {
        let mut corrupt = body.to_vec();
        corrupt[field] ^= 0xff;
        let mut reads = Vec::new();
        let result = AcquiredPackRead::acquire(
            packs[0].info(),
            &mut Plan(PackReadChoice::Whole),
            |offset, out| {
                reads.push((offset, out.len()));
                out.copy_from_slice(&corrupt[offset..offset + out.len()]);
                Ok(())
            },
        );
        assert_eq!(result, Err(PersistenceError::Malformed));
        assert_eq!(reads, vec![(0, 24)]);
    }
    assert!(matches!(
        h.storage
            .read_pack_selection(i64::MAX, &mut Plan(PackReadChoice::Whole)),
        Err(PersistenceError::Missing)
    ));
    // Successful checked close/commit leaves the same session usable.
    assert_eq!(
        storage
            .reader()
            .unwrap()
            .read_objects(&[object.id()])
            .unwrap()[0],
        object.canonical()
    );
}

#[test]
fn single_pass_pack_queries_skip_cast_and_read_mmap_configures_reader_only() {
    let t = support::Temp::new("pack-explain-mmap");
    let db_path = t.join("db");
    let h = SqliteHandles::create(
        PersistenceConfig::sqlite(&db_path).with_sqlite_profile(SqlitePersistenceProfile::Normal),
        StoragePolicy::frozen_default(),
        &HistoryCatalogConfig {
            binding_key: b"pack-explain-mmap".to_vec(),
            cursor_key: [22; 32],
            incarnation: 1,
        },
    )
    .unwrap();
    // Writable session keeps its open validation settings (page_size=4096, mmap_size=0, cache_size=-2048).
    assert_eq!(h.profile().page_size, 4096);
    assert_eq!(h.profile().mmap_size, 0);
    assert_eq!(h.profile().cache_size, -2048);
    h.enable_read_mmap(2_147_418_112).unwrap();
    assert_eq!(
        layerfs_persistence::internals::sqlite_mmap_and_cache(&h).unwrap(),
        (0, -2048)
    );

    // Read-only session starts at open defaults and enables 2 GiB mmap + 16 MiB cache.
    let reader = SqliteHandles::open_read_only(
        PersistenceConfig::sqlite(&db_path).with_sqlite_profile(SqlitePersistenceProfile::Normal),
        b"pack-explain-mmap",
        [22; 32],
    )
    .unwrap();
    assert_eq!(
        layerfs_persistence::internals::sqlite_mmap_and_cache(&reader).unwrap(),
        (0, -2048)
    );
    let before = reader.diagnostics().unwrap();
    reader.enable_read_mmap(2_147_418_112).unwrap();
    let after = reader.diagnostics().unwrap();
    assert_eq!(after.statements - before.statements, 2);
    assert_eq!(
        layerfs_persistence::internals::sqlite_mmap_and_cache(&reader).unwrap(),
        (2_147_418_112, -16384)
    );

    // Negative mmap budget leaves a read-only session at open defaults.
    let reader_neg = SqliteHandles::open_read_only(
        PersistenceConfig::sqlite(&db_path).with_sqlite_profile(SqlitePersistenceProfile::Normal),
        b"pack-explain-mmap",
        [22; 32],
    )
    .unwrap();
    reader_neg.enable_read_mmap(-1).unwrap();
    assert_eq!(
        layerfs_persistence::internals::sqlite_mmap_and_cache(&reader_neg).unwrap(),
        (0, -2048)
    );

    // Check bundled SQLite EXPLAIN bytecode for both pack queries in objects/read.rs.
    let db = rusqlite::Connection::open(&db_path).unwrap();
    for (sql, params) in [
        (
            "EXPLAIN SELECT pack_id,domain,CASE WHEN (CASE WHEN typeof(digest)='blob' THEN length(digest) ELSE NULL END)=32 THEN digest END,length FROM pack WHERE pack_id IN(1) ORDER BY pack_id",
            &[][..],
        ),
        (
            "EXPLAIN SELECT CASE WHEN (CASE WHEN typeof(body)='blob' THEN length(body) ELSE NULL END)=?2 THEN body END FROM pack WHERE pack_id=?1",
            &[1_i64, 1_i64][..],
        ),
    ] {
        let mut stmt = db.prepare(sql).unwrap();
        let rows: Vec<(String, i64)> = stmt
            .query_map(rusqlite::params_from_iter(params.iter()), |row| {
                Ok((row.get::<_, String>(1)?, row.get::<_, i64>(6)?))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(!rows.is_empty(), "empty EXPLAIN output for {sql}");
        assert!(
            !rows.iter().any(|(op, _)| op == "Cast"),
            "unexpected Cast opcode in {sql}: {rows:?}"
        );
        assert!(
            rows.iter().any(|(op, p5)| op == "Column" && (*p5 & 64) != 0),
            "missing OPFLAG_LENGTHARG on Column in {sql}: {rows:?}"
        );
    }
}
