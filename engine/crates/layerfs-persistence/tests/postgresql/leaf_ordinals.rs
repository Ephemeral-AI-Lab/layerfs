//! #1439: an inode leaf names its values by ordinals the Save that stored it
//! gave them, and a leaf's program copies runs of bytes of its base's body,
//! parts of an ordinal too. Another writer's body of the same leaf has other
//! ordinals, so a program built on this Save's own body of a base that writer
//! stored first makes ordinals of neither, at any chain depth. Every leaf
//! here must read back, its bytes compared, on real PostgreSQL and SQLite. The
//! fault is shown on PostgreSQL; the tests on SQLite are controls.
//!
//! The tests `…_backstop_alone_…` and `…_kept_…` run with selection's own
//! checks off (`Storage::set_save_settles`).
use crate::chains::{noise, storage, url, whole, Store};
use crate::unsettled_bases::{
    self, is_kept, kept, unlike_files, Race, Raced, LATER, UNREADABLE, UNSTORED,
};
use layerfs_content::{
    inode_leaf::{encode_inode_value, InodeKind, InodeLeaf, InodeLeafRow, InodeValue},
    object::inode_leaf::{InodeMetadata, LEAF_ROW_BYTES},
    AdvisoryPredecessors, FinalizedConsumer, FinalizedObject, ObjectId, ObjectRole,
};
use layerfs_history::HistoryCatalogConfig;
use layerfs_persistence::{
    PersistenceConfig, SqliteAcquisitionSchema, SqliteHandles, SqlitePersistenceProfile,
};
use layerfs_storage::{policy::StoragePolicy, port::PackPersistence, Storage, StorageError};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

/// The `nth` leaf of 64 rows, each value named by `named`.
fn leaf(nth: u64, named: impl Fn(u64) -> String) -> FinalizedObject {
    let rows: Vec<_> = (1..=64_u64)
        .map(|row| InodeLeafRow {
            serial: nth * 64 + row,
            value: encode_inode_value(InodeValue {
                kind: InodeKind::RegularFile,
                namespace_ref_count: 1,
                content_root: ObjectId::for_bytes(named(row).as_bytes()),
                metadata_root: InodeMetadata::Root(ObjectId::for_bytes(b"metadata")),
            }),
        })
        .collect();
    let subtree_bytes = rows.len() as u64 * LEAF_ROW_BYTES as u64;
    let canonical = InodeLeaf {
        subtree_bytes,
        rows,
    }
    .encode()
    .unwrap();
    FinalizedObject::new(ObjectRole::InodeLeaf, canonical).unwrap()
}

fn base() -> FinalizedObject {
    leaf(0, |row| format!("value {row}"))
}

/// The base, and leaves enough to seal its group, which share one value: this
/// Save gives the base's values and the late leaves' neighbouring ordinals.
fn first(more: u64) -> Vec<FinalizedObject> {
    let mut first = vec![base()];
    first.extend((1..=more).map(|nth| leaf(nth, |_| "one".to_owned())));
    first
}

/// Twelve versions of the base, one new value each.
fn late() -> Vec<FinalizedObject> {
    let predecessors = || AdvisoryPredecessors::explicit(base().id()).unwrap();
    (1..=12)
        .map(|new| {
            leaf(0, |row| match row == 5 * new {
                true => format!("new value {new}"),
                false => format!("value {row}"),
            })
            .with_predecessors(predecessors())
        })
        .collect()
}

/// The other writer: its first ordinals go to 320 values of its own, then it
/// stores the base, whole.
fn other_stores(theirs: &Storage) {
    for nth in 900..905 {
        let own = leaf(nth, |row| format!("their value {nth} {row}"));
        crate::chains::save(theirs, vec![own]);
    }
    crate::chains::save(theirs, vec![base()]);
}

/// Every one of `objects` reads back from `reader`.
fn reads_back(reader: &Storage, objects: &[FinalizedObject]) {
    let mut failures = Vec::new();
    for (at, object) in objects.iter().enumerate() {
        match reader.reader().unwrap().read_objects(&[object.id()]) {
            Ok(read) => assert!(read[0] == object.canonical(), "object {at}: other bytes"),
            Err(error) => failures.push(format!("object {at}: {error:?}")),
        }
    }
    let all = objects.len();
    assert!(
        failures.is_empty(),
        "{} of {all} do not read back: {failures:?}",
        failures.len()
    );
}

/// What the Store has of `objects` reads back after a refused Save, and they
/// all do once the Save is made again.
fn refused(provider: &Arc<dyn PackPersistence>, objects: &[FinalizedObject], error: &StorageError) {
    let fresh = || Storage::new(provider.clone()).unwrap();
    let mut rows = Vec::new();
    for some in objects.chunks(100) {
        let ids: Vec<_> = some.iter().map(FinalizedObject::id).collect();
        provider.locate(&ids, &mut rows).unwrap();
    }
    let has =
        |object: &&FinalizedObject| rows.iter().any(|row| row.location.object_id == object.id());
    let stored: Vec<_> = objects.iter().filter(has).cloned().collect();
    eprintln!("ALONE {error:?}; {} objects stored", stored.len());
    reads_back(&fresh(), &stored);
    crate::chains::save(&fresh(), objects.to_vec());
    reads_back(&fresh(), objects);
}

/// A captured Save on PostgreSQL: the base is in its first wave, in flight
/// while the other session stores it, and the late leaves come before that
/// wave lands.
fn on_postgresql(tag: &str, checks: bool) {
    let Some(url) = url() else { return };
    let store = Store::with_policy(&url, tag, StoragePolicy::default());
    let other = store.open();
    let race = Arc::new(Race::default());
    *race.before.lock().unwrap() = Some(Box::new(move || other_stores(&storage(&other))));
    let provider: Arc<dyn PackPersistence> = store.handles.storage.clone();
    let mine = Storage::new(Arc::new(Raced {
        inner: provider.clone(),
        race: race.clone(),
    }))
    .unwrap();
    unsettled_bases::checks(&mine, checks);
    let unlike = |seeds| unlike_files(seeds).collect::<Vec<_>>();
    let second = LATER as u64;
    let objects = [first(200), unlike(0..second), late(), unlike(second..100)].concat();
    // The last of the late leaves.
    let later = objects.len() - unlike(second..100).len() - 1;
    race.until(later);
    let save = mine.begin_save().unwrap();
    let mut sink = save.captured_sink();
    let mut failed = None;
    for object in &objects {
        race.gives();
        if sink.accept(object.clone()).is_err() {
            failed = Some(save.take_failure().expect("the failure of the Save"));
            break;
        }
    }
    let ended = match failed {
        Some(error) => Err(error),
        None => save.finish(),
    };
    let sent = race.sent_at_release.load(Ordering::SeqCst);
    eprintln!("RACED {{\"case\":\"{tag}\",\"sent_at_release\":{sent}}}");
    race.assert_reached(later);
    match (ended, checks) {
        (Ok(outcome), true) => {
            race.assert_all_lost(&outcome);
            assert_eq!(outcome.reused, 1, "the base lost, and nothing else");
            reads_back(&Storage::new(provider).unwrap(), &objects);
        }
        (Err(error), false) => {
            assert_refusal(&error);
            refused(&provider, &objects, &error);
        }
        (ended, _) => panic!("checks {checks}: {:?}", ended.map(|outcome| outcome.reused)),
    }
}

/// A plain Save on SQLite, which has no wave in flight: the base waits in
/// this Save's open pack while the other writer stores it, and the late leaves
/// come after. The base in the open group is no base at all (`WaveSource::own`):
/// with the checks off the late leaves are stored whole, and with them on
/// selection stores its own record of the base first. Every leaf reads back.
fn on_sqlite(checks: bool) {
    // With 60 leaves and more the base is published before the other comes.
    let refused: Vec<_> = [0, 10, 30]
        .into_iter()
        .map(|more| (more, on_sqlite_after(more, checks)))
        .collect();
    eprintln!("RACED {{\"case\":\"sqlite\",\"checks\":{checks},\"refused_after\":{refused:?}}}");
    assert!(
        refused.iter().all(|(_, refused)| !*refused),
        "refused: {refused:?}"
    );
}

/// Whether the Save was refused, with `more` leaves after the base in it.
fn on_sqlite_after(more: u64, checks: bool) -> bool {
    // Two of the tests here have the same `checks`, and run side by side.
    static NTH: AtomicUsize = AtomicUsize::new(0);
    let nth = NTH.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("lfs414-leaf-{}-{nth}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let config = PersistenceConfig::sqlite(dir.join("store.sqlite"))
        .with_sqlite_profile(SqlitePersistenceProfile::Normal)
        .with_sqlite_acquisition(SqliteAcquisitionSchema::Tables);
    let catalog = HistoryCatalogConfig {
        binding_key: b"leaf".to_vec(),
        cursor_key: [7; 32],
        incarnation: 1,
    };
    let handles = SqliteHandles::create(config, StoragePolicy::default(), &catalog).unwrap();
    let provider: Arc<dyn PackPersistence> = handles.storage.clone();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let race = Arc::new(Race::default());
        let mine = Storage::new(Arc::new(Raced {
            inner: provider.clone(),
            race: race.clone(),
        }))
        .unwrap();
        unsettled_bases::checks(&mine, checks);
        // A Save handles objects by the 4 MiB: the files push the base into
        // its pack before the other writer comes.
        let mut objects = first(more);
        let file = objects.len();
        objects.extend((0..40).map(|seed| whole(&noise(seed + 31, 128 * 1024 - 1))));
        let save = mine.begin_save().unwrap();
        for object in &objects {
            save.accept(object.clone()).unwrap();
        }
        let stored = |object: &FinalizedObject| {
            let mut rows = Vec::new();
            provider.locate(&[object.id()], &mut rows).unwrap();
            !rows.is_empty()
        };
        assert!(stored(&objects[file]), "{more}: the base was handled");
        assert!(!stored(&objects[0]), "{more}: the base waits in its pack");
        other_stores(&Storage::new(provider.clone()).unwrap());
        let mut ended = Ok(());
        for object in late() {
            objects.push(object.clone());
            ended = ended.and_then(|()| save.accept(object));
        }
        match (ended.and_then(|()| save.finish()), checks) {
            (Ok(outcome), _) => {
                race.assert_all_lost(&outcome);
                assert_eq!(outcome.reused, 1, "{more}: the base lost, and nothing else");
                reads_back(&Storage::new(provider.clone()).unwrap(), &objects);
                false
            }
            (Err(error), false) => {
                assert_refusal(&error);
                refused(&provider, &objects, &error);
                true
            }
            (Err(error), true) => panic!("{more}: the Save failed: {error:?}"),
        }
    }));
    drop(provider);
    drop(handles);
    let _ = std::fs::remove_dir_all(&dir);
    result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// The words of the last check: the base is this Save's and not stored, or, for
/// a choice kept until it was, the record does not read back.
fn assert_refusal(error: &StorageError) {
    let expected = match is_kept() {
        true => UNREADABLE,
        false => UNSTORED,
    };
    assert!(error.to_string().contains(expected), "{error}");
}

#[test]
fn postgresql_a_leaf_keeps_its_values_on_a_base_with_other_ordinals() {
    on_postgresql("leaf_ordinals", true);
}

#[test]
fn postgresql_backstop_alone_a_leaf_on_a_base_with_other_ordinals() {
    on_postgresql("leaf_ordinals_alone", false);
}

#[test]
fn sqlite_a_leaf_keeps_its_values_on_a_base_with_other_ordinals() {
    on_sqlite(true);
}

#[test]
fn sqlite_backstop_alone_a_leaf_on_a_base_with_other_ordinals() {
    on_sqlite(false);
}

/// The program was made while the base was this Save's, in flight; it is
/// checked after the base lost, stored and shallow.
#[test]
fn postgresql_kept_a_leaf_on_a_base_with_other_ordinals() {
    kept(|| on_postgresql("leaf_ordinals_kept", false));
}

#[test]
fn sqlite_kept_a_leaf_on_a_base_with_other_ordinals() {
    kept(|| on_sqlite(false));
}
