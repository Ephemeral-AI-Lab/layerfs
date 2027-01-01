//! #41: a mark holds a bounded amount of memory whatever the Store's size.
//! It reads the Store's locators in blocks instead of holding them, keeps one
//! bit per object for what it reached, and sorts what does not fit its bounds
//! through unnamed files. These Stores cross those bounds: more locators than
//! one read takes, and, under the least budget, more reached objects than a
//! sorter holds.
#![cfg(any(target_os = "macos", target_os = "linux"))]
use crate::support;

use layerfs_content::{FinalizedObject, ObjectId};
use layerfs_persistence::{
    CompactPath, CompactRequest, PersistenceConfig, SqliteHandles, SqlitePersistenceProfile,
};
use std::collections::BTreeSet;
use support::doctor::Fixture;
use support::marks::{leaf, left_beside, publish_files, retain, small_file, LEAST_BUDGET};

/// The reached objects are found among many blocks of locators, most of them
/// dead: the listed set is exactly the retained roots, and a rebuild writes
/// exactly those to its scratch and keeps them.
#[test]
fn a_mark_finds_its_objects_among_many_blocks_of_locators() {
    let f = Fixture::new();
    let files: Vec<_> = (0..20_000u64).map(small_file).collect();
    let packs = publish_files(&f, &files);
    // One object in sixty-seven is retained, from every pack and from the
    // first and the last block of identities.
    let mut by_identity: Vec<ObjectId> = files.iter().map(FinalizedObject::id).collect();
    by_identity.sort_unstable();
    let mut kept: BTreeSet<ObjectId> = by_identity.iter().copied().step_by(67).collect();
    kept.insert(by_identity[0]);
    kept.insert(by_identity[by_identity.len() - 1]);
    retain(
        &f.handles,
        &files
            .iter()
            .map(FinalizedObject::id)
            .filter(|id| kept.contains(id))
            .collect::<Vec<_>>(),
    );

    let mark = f.handles.history.mark().unwrap();
    assert_eq!(
        mark.objects().objects(),
        kept.iter().copied().collect::<Vec<_>>(),
        "exactly the retained roots, in identity order"
    );
    assert_eq!(mark.objects().len(), kept.len());
    assert_eq!(mark.objects().packs(), packs, "every pack holds a root");
    assert_eq!(mark.scratch_bytes(), 0, "this much is sorted in memory");

    let store = f.temp.join("store.sqlite");
    let Fixture { handles, temp, .. } = f;
    let receipt = handles
        .compact(&CompactRequest {
            op_id: [7; 16],
            ..CompactRequest::default()
        })
        .unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    let reopened = SqliteHandles::open_writable(
        PersistenceConfig::sqlite(store).with_sqlite_profile(SqlitePersistenceProfile::Normal),
        b"doctor-adversarial",
        [71; 32],
    )
    .unwrap();
    let after = reopened.history.mark().unwrap();
    assert_eq!(
        after.objects().objects(),
        kept.iter().copied().collect::<Vec<_>>(),
        "the rebuilt Store keeps the same objects"
    );
    let located: i64 = rusqlite::Connection::open(temp.join("store.sqlite"))
        .unwrap()
        .query_row("SELECT count(*) FROM object_location", [], |row| row.get(0))
        .unwrap();
    assert_eq!(located as usize, kept.len(), "and locates no other");
}

/// More objects are reached than a sorter holds: the mark writes sorted runs
/// to its unnamed files, merges them, and keeps the same set. Each root is an
/// extent page naming 120 payload objects, so the wave after the roots holds
/// every payload object.
#[test]
fn a_mark_that_sorts_through_files_keeps_the_same_set() {
    const LEAVES: usize = 100;
    const EXTENTS: usize = 120;
    let f = Fixture::new();
    f.handles.history.set_mark_budget(LEAST_BUDGET);
    let files: Vec<_> = (0..(LEAVES * EXTENTS) as u64).map(small_file).collect();
    let packs = publish_files(&f, &files);
    // One page in ten names an object of the first page instead of one of its own.
    let leaves: Vec<ObjectId> = files
        .chunks(EXTENTS)
        .enumerate()
        .map(|(index, group)| {
            let mut ids: Vec<ObjectId> = group.iter().map(FinalizedObject::id).collect();
            if index % 10 == 1 {
                ids[0] = files[0].id();
            }
            leaf(&f, &ids)
        })
        .collect();
    retain(&f.handles, &leaves);
    // The first object of each page that names `files[0]` instead is dead.
    let dead: BTreeSet<ObjectId> = files
        .chunks(EXTENTS)
        .enumerate()
        .filter(|(index, _)| index % 10 == 1)
        .map(|(_, group)| group[0].id())
        .collect();
    let mut expected: BTreeSet<ObjectId> = files
        .iter()
        .map(FinalizedObject::id)
        .filter(|id| !dead.contains(id))
        .collect();
    expected.extend(leaves.iter().copied());

    let mark = f.handles.history.mark().unwrap();
    assert!(
        mark.scratch_bytes() > 0,
        "the reached records did not fit a sorter and were written out"
    );
    assert_eq!(mark.objects().len(), expected.len());
    assert_eq!(
        mark.objects().objects(),
        expected.iter().copied().collect::<Vec<_>>(),
        "exactly the pages and the payload objects they name"
    );
    for pack in &packs {
        assert!(mark.objects().packs().contains(pack));
    }
    assert_eq!(
        mark.objects().waste().dead_in_retained_packs_bytes() > 0,
        !dead.is_empty(),
        "the unnamed payload objects are dead records of retained packs"
    );
    assert!(left_beside(&f).is_empty(), "no sort file keeps a name");

    // A second mark sorts through files again and answers the same.
    let again = f.handles.history.mark().unwrap();
    assert_eq!(again.objects(), mark.objects());
    assert_eq!(again.mark_bytes(), mark.mark_bytes());

    // The compaction's own mark does not list the objects; it takes the
    // `none` path here and reports what its sorting wrote.
    let Fixture { handles, temp, .. } = f;
    let receipt = handles
        .compact(&CompactRequest {
            op_id: [9; 16],
            ..CompactRequest::default()
        })
        .unwrap();
    assert_eq!(receipt.path, CompactPath::None);
    assert!(receipt.peak_temp_bytes > 0);
    let lock = temp.join("store.sqlite.lock");
    if let Ok(meta) = std::fs::symlink_metadata(&lock) {
        assert!(meta.is_file() && meta.len() == 0, "lock side file is inert");
    }
    let left: Vec<_> = std::fs::read_dir(temp.join("."))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name != "store.sqlite" && name != "store.sqlite.lock")
        .collect();
    assert!(
        left.is_empty(),
        "nothing is left beside the Store: {left:?}"
    );
}
