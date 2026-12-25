//! A delta base whose `object_location` row was removed from outside while a
//! handle still remembers its place: the next Save on that handle finds the
//! base in memory. It must not store a record that names it, for nobody could
//! read it. The publication refuses the Save instead, on SQLite and on
//! PostgreSQL (plain and captured publications), and the Save made again on the
//! same handle stores the object whole.
//!
//! One thread: the order is only that of the calls. PostgreSQL needs
//! `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::chains::{hinted, noise, url, whole, Store};
use layerfs_content::{
    file::mapping::encode_chunk_object,
    inode_leaf::{encode_inode_value, InodeKind, InodeLeaf, InodeLeafRow, InodeValue},
    object::{
        encode_bytes_object,
        inode_leaf::{InodeMetadata, LEAF_ROW_BYTES},
    },
    FinalizedConsumer, FinalizedObject, ObjectId, ObjectRole,
};
use layerfs_history::HistoryCatalogConfig;
use layerfs_persistence::{
    PersistenceConfig, SqliteAcquisitionSchema, SqliteHandles, SqlitePersistenceProfile,
};
use layerfs_storage::{policy::StoragePolicy, port::PackPersistence};
use layerfs_storage::{Storage, StorageError, WriteOutcome};
use std::sync::Arc;

const REFUSAL: &str = "delta base is no longer stored; nothing was stored";

/// Version `at` of `len` bytes, eight of them from the version before.
fn edited(seed: u64, len: usize, at: usize) -> Vec<u8> {
    let mut bytes = noise(seed, len);
    for edit in 0..at {
        bytes[100 + edit * 90..][..8].copy_from_slice(&(edit as u64 + 1).to_le_bytes());
    }
    bytes
}

/// A page of `role`, its bytes unlike those of another role.
fn page(role: ObjectRole, at: usize) -> FinalizedObject {
    let bytes = edited(40 + u64::from(role.code()), 2_000, at);
    FinalizedObject::new(role, encode_bytes_object(&bytes).unwrap()).unwrap()
}

fn file(seed: u64, at: usize) -> FinalizedObject {
    whole(&edited(seed, 8 * 1024, at))
}

fn chunk(at: usize) -> FinalizedObject {
    let bytes = encode_chunk_object(&edited(33, 16 * 1024, at)).unwrap();
    FinalizedObject::new(ObjectRole::Chunk, bytes).unwrap()
}

/// Version `at` of an inode leaf of 64 rows: its first `at` values are new.
fn leaf(at: usize) -> FinalizedObject {
    let rows: Vec<_> = (1..=64_u64)
        .map(|serial| InodeLeafRow {
            serial,
            value: encode_inode_value(InodeValue {
                kind: InodeKind::RegularFile,
                namespace_ref_count: 1,
                content_root: ObjectId::for_bytes(
                    format!("{serial} {}", serial <= at as u64).as_bytes(),
                ),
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

/// Every way an object comes to a base: the name, the base, and the object.
fn kinds() -> Vec<(&'static str, FinalizedObject, FinalizedObject)> {
    let declared = |name, version: &dyn Fn(usize) -> FinalizedObject| {
        (name, version(0), hinted(version(1), &version(0)))
    };
    vec![
        ("similar file", file(31, 0), file(31, 1)),
        declared("declared file", &|at| file(32, at)),
        declared("chunk", &chunk),
        declared("directory page", &|at| page(ObjectRole::DirectoryLeaf, at)),
        declared("extent page", &|at| page(ObjectRole::ExtentLeaf, at)),
        declared("inode branch", &|at| page(ObjectRole::InodeBranch, at)),
        declared("inode leaf", &leaf),
    ]
}

/// One Save of `object` on `storage`, by the publication a Commit's captured
/// output takes, or the plain one.
fn save(
    storage: &Storage,
    object: &FinalizedObject,
    captured: bool,
) -> Result<WriteOutcome, StorageError> {
    let save = storage.begin_save().unwrap();
    let accepted = match captured {
        true => save.captured_sink().accept(object.clone()).is_ok(),
        false => save.accept(object.clone()).is_ok(),
    };
    assert!(accepted, "{:?}", save.take_failure());
    save.finish()
}

fn read(provider: &Arc<dyn PackPersistence>, object: &FinalizedObject) -> Result<(), String> {
    let storage = Storage::new(provider.clone()).unwrap();
    let read = storage.reader().unwrap().read_objects(&[object.id()]);
    let read = read.map_err(|error| format!("{error:?}"))?;
    assert!(read[0] == object.canonical(), "other bytes");
    Ok(())
}

/// Stores each kind's base and, on the same handle, the object on it once
/// `lose` removed the base's row.
fn vanished(provider: &Arc<dyn PackPersistence>, captured: bool, lose: &mut dyn FnMut(ObjectId)) {
    let mut unreadable = Vec::new();
    for (kind, base, object) in kinds() {
        let mine = Storage::new(provider.clone()).unwrap();
        save(&mine, &base, captured).unwrap();
        lose(base.id());
        let ended = save(&mine, &object, captured);
        println!(
            "VANISHED {kind}, captured {captured}: {:?}, read {:?}",
            ended.as_ref().map(|saved| saved.prefix_records),
            read(provider, &object)
        );
        match ended {
            Ok(_) => unreadable.push((kind, read(provider, &object))),
            Err(error) => {
                assert!(error.to_string().contains(REFUSAL), "{kind}: {error}");
                let mut rows = Vec::new();
                provider.locate(&[object.id()], &mut rows).unwrap();
                assert!(rows.is_empty(), "{kind}: nothing was stored");
                // Made again, the Save asks the Store and finds no base.
                let again = save(&mine, &object, captured).unwrap();
                assert_eq!(again.inserted, 1, "{kind}");
                read(provider, &object).unwrap();
            }
        }
    }
    assert!(
        unreadable.is_empty(),
        "accepted on a base that is not stored: {unreadable:?}"
    );
}

/// The same objects on bases that are stored: the check refuses none.
fn stored(provider: &Arc<dyn PackPersistence>, captured: bool) {
    for (kind, base, object) in kinds() {
        let mine = Storage::new(provider.clone()).unwrap();
        save(&mine, &base, captured).unwrap();
        save(&mine, &object, captured).unwrap();
        read(provider, &object).unwrap_or_else(|error| panic!("{kind}: {error}"));
    }
}

fn on_sqlite(tag: &str, run: impl Fn(&Arc<dyn PackPersistence>, &mut dyn FnMut(ObjectId))) {
    let dir = std::env::temp_dir().join(format!("lfs-vanished-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("store.sqlite");
    let config = PersistenceConfig::sqlite(&path)
        .with_sqlite_profile(SqlitePersistenceProfile::Normal)
        .with_sqlite_acquisition(SqliteAcquisitionSchema::Tables);
    let catalog = HistoryCatalogConfig {
        binding_key: b"vanished".to_vec(),
        cursor_key: [7; 32],
        incarnation: 1,
    };
    let handles = SqliteHandles::create(config, StoragePolicy::default(), &catalog).unwrap();
    let provider: Arc<dyn PackPersistence> = handles.storage.clone();
    run(&provider, &mut |id| {
        let admin = rusqlite::Connection::open(&path).unwrap();
        // The index of similar files names the row: only damage removes it.
        admin.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
        let removed = admin.execute(
            "DELETE FROM object_location WHERE object_id=?1",
            [id.as_bytes().as_slice()],
        );
        assert_eq!(removed.unwrap(), 1, "the base's row");
    });
    drop(provider);
    drop(handles);
    let _ = std::fs::remove_dir_all(&dir);
}

fn on_postgresql(tag: &str, run: impl Fn(&Arc<dyn PackPersistence>, &mut dyn FnMut(ObjectId))) {
    let Some(url) = url() else { return };
    let store = Store::with_policy(&url, tag, StoragePolicy::default());
    let provider: Arc<dyn PackPersistence> = store.handles.storage.clone();
    let mut admin = store.admin();
    run(&provider, &mut |id| {
        let removed = admin.execute(
            "DELETE FROM object_location WHERE object_id=$1",
            &[&id.as_bytes().as_slice()],
        );
        assert_eq!(removed.unwrap(), 1, "the base's row");
    });
}

#[test]
fn sqlite_a_save_on_a_base_whose_row_vanished_is_refused() {
    on_sqlite("plain", |provider, lose| vanished(provider, false, lose));
}

#[test]
fn postgresql_a_save_on_a_base_whose_row_vanished_is_refused() {
    on_postgresql("vanished", |provider, lose| vanished(provider, false, lose));
}

#[test]
fn postgresql_a_captured_save_on_a_base_whose_row_vanished_is_refused() {
    on_postgresql("vanished_c", |provider, lose| {
        vanished(provider, true, lose)
    });
}

#[test]
fn a_save_on_a_stored_base_is_not_refused() {
    on_sqlite("stored", |provider, _| stored(provider, false));
    on_postgresql("base_stored", |provider, _| {
        stored(provider, false);
    });
    on_postgresql("base_stored_c", |provider, _| stored(provider, true));
}

/// The base is stored and one below it is not: the damage is older than the
/// Save, and the base cannot be read either where its chain is walked.
#[test]
fn a_base_whose_own_base_vanished_is_not_noticed() {
    let run = |provider: &Arc<dyn PackPersistence>, lose: &mut dyn FnMut(ObjectId)| {
        let mine = Storage::new(provider.clone()).unwrap();
        let first = file(34, 0);
        let (second, third) = (
            hinted(file(34, 1), &first),
            hinted(file(34, 2), &file(34, 1)),
        );
        save(&mine, &first, false).unwrap();
        save(&mine, &second, false).unwrap();
        lose(first.id());
        let ended = save(&mine, &third, false).map(|saved| saved.prefix_records);
        println!(
            "VANISHED below: {ended:?}, base {:?}, object {:?}",
            read(provider, &second),
            read(provider, &third)
        );
        assert_eq!(
            read(provider, &second).is_ok(),
            read(provider, &third).is_ok(),
            "the object reads as its base does"
        );
    };
    on_sqlite("below", run);
    on_postgresql("below", run);
}
