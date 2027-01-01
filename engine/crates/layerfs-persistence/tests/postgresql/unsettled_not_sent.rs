//! #1439: with nothing in flight, another writer can still store first an
//! object that waits in this Save's open pack, on a deeper chain; the
//! similarity index, read only then, proposes it, or one whose chain passes
//! through it. On SQLite and PostgreSQL, over the plain publication
//! (`sql/postgresql/metadata/publish_rows.sql`).
//!
//! The tests `…_backstop_alone_…` run with selection's own checks off
//! (`Storage::set_save_settles`): the Save is refused instead of storing a
//! record nobody could read (`save/publish/backstop.rs`), and succeeds when it
//! is made again. Where the base itself waits in this Save's open group, it is
//! no base, and the new file is stored whole (`WaveSource::own`).
use crate::chains::{hinted, noise, url, whole, Store};
use crate::unsettled_bases::{alone, is_alone, is_kept, kept, version, Race, Raced, UNREADABLE};
use crate::unsettled_bases::{cap, checks, chunk_chain, chunk_version};
use layerfs_content::{file::mapping::encode_chunk_object, FinalizedObject, ObjectRole};
use layerfs_history::HistoryCatalogConfig;
use layerfs_persistence::{
    PersistenceConfig, SqliteAcquisitionSchema, SqliteHandles, SqlitePersistenceProfile,
};
use layerfs_storage::{policy::StoragePolicy, port::PackPersistence};
use layerfs_storage::{Storage, StorageResult, WriteOutcome};
use std::sync::Arc;

/// One plain Save over `provider`: its first file, on a stored base, waits in
/// the open pack while a second writer stores that file at chain depth
/// `edited` and versions after it to the cap, each found by the similarity
/// index alone. Then the Save reaches a new file like them. One thread: the
/// interleaving is only the order of calls. With `refusal` selection's checks
/// are off and the Save fails with those words.
fn a_file_not_sent_yet(provider: &Arc<dyn PackPersistence>, edited: usize, refusal: Option<&str>) {
    let last = cap();
    let writer = || Storage::new(provider.clone()).unwrap();
    let theirs = writer();
    crate::chains::save(&theirs, vec![version(0)]);
    let (mine, race) = raced(provider);
    checks(&mine, refusal.is_none());
    let save = mine.begin_save().unwrap();
    let mut objects = vec![hinted(version(edited), &version(0))];
    // Three waves of 4 MiB: what comes before the last ones is handled.
    objects.extend((0..400).map(|seed| {
        let bytes = encode_chunk_object(&noise(seed + 31, 32 * 1024)).unwrap();
        FinalizedObject::new(ObjectRole::Chunk, bytes).unwrap()
    }));
    for object in &objects {
        save.accept(object.clone()).unwrap();
    }
    for at in 1..=last {
        crate::chains::save(&theirs, vec![version(at)]);
    }
    objects.push(version(last + 1));
    let ended = save.accept(version(last + 1)).and_then(|()| save.finish());
    ends(provider, (&mine, &race), &objects, ended, refusal);
}

/// The handle of the Save under test, and what its publications lost.
fn raced(provider: &Arc<dyn PackPersistence>) -> (Storage, Arc<Race>) {
    let race = Arc::new(Race::default());
    let mine = Storage::new(Arc::new(Raced {
        inner: provider.clone(),
        race: race.clone(),
    }));
    (mine.unwrap(), race)
}

/// The Save of `objects` on `mine` ended as `refusal` says; whatever the Store
/// has then reads back, and a refused Save succeeds when it is made again.
fn ends(
    provider: &Arc<dyn PackPersistence>,
    (mine, race): (&Storage, &Race),
    objects: &[FinalizedObject],
    ended: StorageResult<WriteOutcome>,
    refusal: Option<&str>,
) {
    let writer = || Storage::new(provider.clone()).unwrap();
    if let Ok(outcome) = &ended {
        eprintln!(
            "RACED reused {} prefix {}",
            outcome.reused, outcome.prefix_records
        );
        race.assert_all_lost(outcome);
        reads_back(&writer(), objects);
    }
    match refusal {
        None => assert_eq!(
            ended.unwrap().reused,
            1,
            "the first file lost, and nothing else"
        ),
        Some(words) => {
            let error = ended.expect_err("a record nobody could read").to_string();
            assert!(error.contains(words), "refused for another reason: {error}");
            let mut rows = Vec::new();
            for some in objects.chunks(100) {
                let ids: Vec<_> = some.iter().map(FinalizedObject::id).collect();
                provider.locate(&ids, &mut rows).unwrap();
            }
            let has = |object: &&FinalizedObject| {
                rows.iter().any(|row| row.location.object_id == object.id())
            };
            let stored: Vec<_> = objects.iter().filter(has).cloned().collect();
            eprintln!("ALONE {error}; {} objects stored", stored.len());
            reads_back(&writer(), &stored);
            // The same objects again, on the same handle.
            crate::chains::save(mine, objects.to_vec());
        }
    }
    reads_back(&writer(), objects);
}

/// Chunks under a cap of 4: this Save's own chunk waits in its open pack, on a
/// stored one, and another writer stores it at depth 3 with one more on it, at
/// the cap. The next chunk is declared on that one.
fn a_chunk_not_sent_yet(provider: &Arc<dyn PackPersistence>, refusal: Option<&str>) {
    let (mine, race) = raced(provider);
    checks(&mine, refusal.is_none());
    let save = mine.begin_save().unwrap();
    // On a stored chunk: its cost, once chosen, is remembered.
    let root = chunk_version(0);
    crate::chains::save(&Storage::new(provider.clone()).unwrap(), vec![root.clone()]);
    let mut objects = vec![hinted(chunk_version(3), &root)];
    objects.extend((0..40).map(|seed| whole(&noise(seed + 31, 128 * 1024 - 1))));
    for object in &objects {
        save.accept(object.clone()).unwrap();
    }
    let theirs = Storage::new(provider.clone()).unwrap();
    for object in chunk_chain(4).split_off(1) {
        crate::chains::save(&theirs, vec![object]);
    }
    let late = hinted(chunk_version(5), &chunk_version(4));
    objects.push(late.clone());
    let ended = save.accept(late).and_then(|()| save.finish());
    ends(provider, (&mine, &race), &objects, ended, refusal);
}

fn cap_of_4() -> StoragePolicy {
    StoragePolicy::new(1, 131_072, 16, 4)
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
    assert!(failures.is_empty(), "do not read back: {failures:?}");
}

fn on_sqlite(edited: usize, refusal: Option<&str>) {
    let tag = format!("file-{edited}-{}-{}", refusal.is_some(), is_alone());
    over_sqlite(&tag, StoragePolicy::default(), |provider| {
        a_file_not_sent_yet(provider, edited, refusal);
    });
}

fn over_sqlite(tag: &str, policy: StoragePolicy, race: impl Fn(&Arc<dyn PackPersistence>)) {
    let dir = std::env::temp_dir().join(format!(
        "lfs414-not-sent-{tag}-{}-{}",
        is_kept(),
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let config = PersistenceConfig::sqlite(dir.join("store.sqlite"))
        .with_sqlite_profile(SqlitePersistenceProfile::Normal)
        .with_sqlite_acquisition(SqliteAcquisitionSchema::Tables);
    let catalog = HistoryCatalogConfig {
        binding_key: b"not-sent".to_vec(),
        cursor_key: [7; 32],
        incarnation: 1,
    };
    let handles = SqliteHandles::create(config, policy, &catalog).unwrap();
    let provider: Arc<dyn PackPersistence> = handles.storage.clone();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        race(&provider);
    }));
    drop(provider);
    drop(handles);
    let _ = std::fs::remove_dir_all(&dir);
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

fn on_postgresql(edited: usize, refusal: Option<&str>) {
    let Some(url) = url() else { return };
    let case = format!(
        "not_sent_{edited}_{}_alone{}",
        refusal.is_some(),
        is_alone()
    );
    let store = Store::with_policy(&url, &case, StoragePolicy::default());
    let provider: Arc<dyn PackPersistence> = store.handles.storage.clone();
    a_file_not_sent_yet(&provider, edited, refusal);
}

#[test]
fn sqlite_a_late_index_proposes_a_file_not_sent_yet() {
    on_sqlite(cap(), None);
}

#[test]
fn sqlite_a_late_index_proposes_a_file_through_one_not_sent_yet() {
    on_sqlite(cap() - 1, None);
}

#[test]
fn postgresql_a_late_index_proposes_a_file_not_sent_yet() {
    on_postgresql(cap(), None);
}

#[test]
fn postgresql_a_late_index_proposes_a_file_through_one_not_sent_yet() {
    on_postgresql(cap() - 1, None);
}

#[test]
fn sqlite_backstop_alone_a_file_not_sent_yet() {
    alone(|| on_sqlite(cap(), None));
}

#[test]
fn postgresql_backstop_alone_a_file_not_sent_yet() {
    alone(|| on_postgresql(cap(), None));
}

#[test]
fn sqlite_kept_a_file_not_sent_yet() {
    kept(|| alone(|| on_sqlite(cap(), None)));
}

#[test]
fn sqlite_backstop_alone_a_chain_through_a_file_not_sent_yet() {
    on_sqlite(cap() - 1, Some(UNREADABLE));
}

#[test]
fn postgresql_backstop_alone_a_chain_through_a_file_not_sent_yet() {
    on_postgresql(cap() - 1, Some(UNREADABLE));
}

#[test]
fn sqlite_kept_a_chain_through_a_file_not_sent_yet() {
    kept(|| on_sqlite(cap() - 1, Some(UNREADABLE)));
}

#[test]
fn sqlite_a_chunk_on_one_whose_base_not_sent_yet_loses() {
    over_sqlite("chunk", cap_of_4(), |provider| {
        a_chunk_not_sent_yet(provider, None);
    });
}

#[test]
fn sqlite_backstop_alone_a_chunk_on_one_whose_base_not_sent_yet_loses() {
    over_sqlite("chunk-alone", cap_of_4(), |provider| {
        a_chunk_not_sent_yet(provider, Some(UNREADABLE));
    });
}
