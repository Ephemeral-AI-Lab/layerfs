//! Real SQLite offset reads preserve the whole-pack digest and exact bytes.
use crate::support;
use layerfs_content::{FinalizedObject, ObjectRole};
use layerfs_history::HistoryCatalogConfig;
use layerfs_persistence::{PersistenceConfig, SqliteHandles};
use layerfs_storage::{
    location::PackInfo, port::*, read::Scan, Storage, StoragePolicy, StorageResult,
};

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
        PersistenceConfig::sqlite(t.join("db")),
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

/// A scan window that meets a pack whose row is gone still reads the packs
/// after it, and the session reads on (layerfs-project#461).
#[test]
fn a_pack_that_is_gone_costs_no_other_file_its_read() {
    let t = support::Temp::new("pack-gone");
    let h = SqliteHandles::create(
        PersistenceConfig::sqlite(t.join("db")),
        StoragePolicy::frozen_default(),
        &HistoryCatalogConfig {
            binding_key: b"pack-gone".to_vec(),
            cursor_key: [22; 32],
            incarnation: 1,
        },
    )
    .unwrap();
    let storage = Storage::new(h.storage.clone()).unwrap();
    // One Save each, so one pack each.
    let files: Vec<_> = (0..4)
        .map(|n| {
            let bytes = format!("the whole of file {n}\n").into_bytes();
            let object = layerfs_content::encode_whole_file_payload(&bytes).unwrap();
            let object = FinalizedObject::new(ObjectRole::WholeFile, object).unwrap();
            let save = storage.begin_save().unwrap();
            save.accept(object.clone()).unwrap();
            save.finish().unwrap();
            (object.id(), bytes)
        })
        .collect();
    let ids: Vec<_> = files.iter().map(|(id, _)| *id).collect();
    let read = |scan: &mut Scan| {
        let mut found = Vec::new();
        let mut take = |_: usize, bytes: StorageResult<&[u8]>| {
            found.push(bytes.ok().map(<[u8]>::to_vec));
            true
        };
        let all = storage.scan(scan, &ids, &mut Vec::new(), &mut take);
        all.map(|()| found)
    };
    let mut scan = Scan::new().unwrap();
    let whole: Vec<_> = files.iter().map(|(_, bytes)| Some(bytes.clone())).collect();
    assert_eq!(read(&mut scan).unwrap(), whole);

    for gone in [1, 0, 3] {
        let sql = rusqlite::Connection::open(t.join("db")).unwrap();
        sql.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
        let guards: Vec<(String, String)> = sql
            .prepare("SELECT name, sql FROM sqlite_schema WHERE type='trigger' AND tbl_name='pack'")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        for (name, _) in &guards {
            sql.execute_batch(&format!("DROP TRIGGER \"{name}\""))
                .unwrap();
        }
        let pack = "DELETE FROM pack WHERE pack_id=(SELECT pack_id FROM object_location WHERE object_id=?1)";
        assert_eq!(
            sql.execute(pack, [ids[gone].as_bytes().to_vec()]).unwrap(),
            1
        );
        for (_, guard) in &guards {
            sql.execute_batch(guard).unwrap();
        }
        let mut rest = read(&mut scan).expect("the read of the other files");
        assert_eq!(rest[gone].take(), None);
        let lost = |n: &usize| [1, 0, 3].iter().position(|gone| gone == n);
        let left = lost(&gone).unwrap();
        for (n, found) in rest.iter().enumerate() {
            let has = lost(&n).is_none_or(|at| at > left);
            assert_eq!(found.is_some(), has, "{n} after {gone}");
            assert!(!has || *found == whole[n]);
        }
        let alone = storage.reader().unwrap().read_objects(&[ids[2]]);
        assert!(alone.unwrap()[0].ends_with(&files[2].1));
    }
}
