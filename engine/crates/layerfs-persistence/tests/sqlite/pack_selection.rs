//! Real SQLite offset reads preserve the whole-pack digest and exact bytes.
use crate::support;
use layerfs_content::{FinalizedObject, ObjectRole};
use layerfs_history::HistoryCatalogConfig;
use layerfs_persistence::{PersistenceConfig, SqliteHandles};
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

#[test]
fn sqlite_dense_scoped_read_uses_ranges_and_keeps_blake3_and_strict_sha256() {
    let t = support::Temp::new("dense-ranged");
    let h = SqliteHandles::create(
        PersistenceConfig::sqlite(t.join("db")),
        StoragePolicy::frozen_default(),
        &HistoryCatalogConfig {
            binding_key: b"dense-ranged".to_vec(),
            cursor_key: [22; 32],
            incarnation: 1,
        },
    )
    .unwrap();
    let mut random = 918_273u64;
    let mut next_bytes = || -> Vec<u8> {
        (0..32_000)
            .map(|_| {
                random ^= random << 13;
                random ^= random >> 7;
                random ^= random << 17;
                random as u8
            })
            .collect()
    };
    let objects: Vec<_> = (0..4)
        .map(|_| {
            FinalizedObject::new(
                ObjectRole::FileState,
                layerfs_content::object::codec::encode_bytes_object(&next_bytes()).unwrap(),
            )
            .unwrap()
        })
        .collect();
    let storage = Storage::new(h.storage.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    for obj in &objects {
        save.accept(obj.clone()).unwrap();
    }
    save.finish().unwrap();

    // Reading all objects of a dense Monolithic pack via read_scoped_pack
    // must choose ranged Units (skipping whole-pack SHA-256), never whole.
    let ids: Vec<_> = objects.iter().map(FinalizedObject::id).collect();
    let mut locs = Vec::new();
    h.storage.locate(&ids, &mut locs).unwrap();
    let pack_id = locs[0].pack.pack_id;
    assert!(locs.iter().all(|loc| loc.pack.pack_id == pack_id));
    let first_group = locs[0].location.group_number;
    let (first_ids, other_ids): (Vec<_>, Vec<_>) = ids
        .iter()
        .zip(&locs)
        .partition(|(_, loc)| loc.location.group_number == first_group);
    let first_ids: Vec<_> = first_ids.into_iter().map(|(id, _)| *id).collect();
    let other_ids: Vec<_> = other_ids.into_iter().map(|(id, _)| *id).collect();
    assert!(
        !other_ids.is_empty(),
        "need >= 2 groups to test unread group"
    );
    assert!(h.storage.prefers_ranged_scoped_reads());

    let got = storage.reader().unwrap().read_objects(&ids).unwrap();
    for (actual, expected) in got.iter().zip(&objects) {
        assert_eq!(actual.as_slice(), expected.canonical());
    }
    let diag = storage.diagnostics();
    assert_eq!(diag.whole_due_density, 0);
    assert_eq!(diag.whole_selected, 0);
    assert_eq!(diag.range_selected, 1);

    // Flip a byte inside an unread group (the tail of the pack body).
    let conn = rusqlite::Connection::open(t.join("db")).unwrap();
    let mut body: Vec<u8> = conn
        .query_row("SELECT body FROM pack WHERE pack_id = ?1", [pack_id], |r| {
            r.get(0)
        })
        .unwrap();
    let header = layerfs_storage::pack::layout::parse_directory_header(&body, body.len()).unwrap();
    let views = layerfs_storage::pack::layout::directory_group_views(&body, header).unwrap();
    let last_group = locs
        .iter()
        .map(|loc| loc.location.group_number)
        .max()
        .unwrap();
    assert_ne!(last_group, first_group);
    let bad_view = views[last_group];
    let good_view = views[first_group];
    let mut corrupt_tail = body.clone();
    corrupt_tail[bad_view.end - 1] ^= 0x01;
    conn.execute_batch("DROP TRIGGER pack_immutable_update;")
        .unwrap();
    conn.execute(
        "UPDATE pack SET body = ?1 WHERE pack_id = ?2",
        rusqlite::params![corrupt_tail, pack_id],
    )
    .unwrap();

    // Scoped read of the uncorrupted group succeeds (proving SHA-256 was
    // skipped), while strict read_packs and read_pack_selection both fail.
    let partial = Storage::new(h.storage.clone()).unwrap();
    let pr = partial.reader().unwrap();
    assert!(pr.read_objects(&first_ids).is_ok());
    let pdiag = partial.diagnostics();
    assert_eq!(pdiag.whole_due_density, 0);
    assert_eq!(pdiag.whole_selected, 0);
    assert_eq!(pdiag.range_selected, 1);
    // Second demand on the same Metadata pack upgrades to whole_for_reuse
    // and catches the unread-group corruption via whole-pack SHA-256.
    assert!(pr.read_objects(&first_ids).is_ok());
    assert!(pr.read_objects(&other_ids).is_err());
    let rdiag = partial.diagnostics();
    assert_eq!(rdiag.read_pack_selections, 2);
    assert_eq!(rdiag.range_selected, 1);
    let mut strict = Vec::new();
    assert!(h.storage.read_packs(&[pack_id], &mut strict).is_err());
    let good_range = PackRange {
        offset: good_view.start,
        length: good_view.end - good_view.start,
    };
    assert!(h
        .storage
        .read_pack_selection(pack_id, &mut Plan(PackReadChoice::Ranges(vec![good_range])))
        .is_err());

    // Flip a raw payload byte inside group 0 and confirm ranged read_objects
    // still fails with StorageError::Integrity("dependency identity").
    let needle = &objects[0].canonical()[64..96];
    let pos = body
        .windows(needle.len())
        .position(|w| w == needle)
        .expect("raw incompressible payload bytes present in pack");
    body[pos] ^= 0x01;
    conn.execute(
        "UPDATE pack SET body = ?1 WHERE pack_id = ?2",
        rusqlite::params![body, pack_id],
    )
    .unwrap();
    drop(conn);
    let fresh = Storage::new(h.storage.clone()).unwrap();
    let err = fresh.reader().unwrap().read_objects(&ids).unwrap_err();
    assert!(matches!(
        err,
        layerfs_storage::StorageError::Integrity("dependency identity")
    ));
    let fdiag = fresh.diagnostics();
    assert_eq!(fdiag.whole_due_density, 0);
    assert_eq!(fdiag.range_selected, 1);
}

#[test]
fn sqlite_group_rows_keeps_whole_density_selection() {
    let t = support::Temp::new("group-rows-density");
    let h = SqliteHandles::create(
        PersistenceConfig::sqlite(t.join("db"))
            .with_sqlite_pack_layout(layerfs_persistence::SqlitePackLayout::GroupRows),
        StoragePolicy::frozen_default(),
        &HistoryCatalogConfig {
            binding_key: b"group-rows-density".to_vec(),
            cursor_key: [23; 32],
            incarnation: 1,
        },
    )
    .unwrap();
    assert!(!h.storage.prefers_ranged_scoped_reads());
    let mut random = 771_913u64;
    let mut next_bytes = || -> Vec<u8> {
        (0..32_000)
            .map(|_| {
                random ^= random << 13;
                random ^= random >> 7;
                random ^= random << 17;
                random as u8
            })
            .collect()
    };
    let objects: Vec<_> = (0..4)
        .map(|_| {
            FinalizedObject::new(
                ObjectRole::FileState,
                layerfs_content::object::codec::encode_bytes_object(&next_bytes()).unwrap(),
            )
            .unwrap()
        })
        .collect();
    let storage = Storage::new(h.storage.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    for obj in &objects {
        save.accept(obj.clone()).unwrap();
    }
    save.finish().unwrap();
    let ids: Vec<_> = objects.iter().map(FinalizedObject::id).collect();
    let got = storage.reader().unwrap().read_objects(&ids).unwrap();
    for (actual, expected) in got.iter().zip(&objects) {
        assert_eq!(actual.as_slice(), expected.canonical());
    }
    let diag = storage.diagnostics();
    assert_eq!(diag.whole_due_density, 1);
    assert_eq!(diag.range_selected, 0);
}
