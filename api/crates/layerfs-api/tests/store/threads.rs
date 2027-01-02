//! Kernel refusals when starting a structural check, snapshot, audit or compaction.
use crate::thread_limit;
use crate::upgrade_support::sqlite_fixture_home;
use layerfs_content::{encode_whole_file_payload, FinalizedObject, ObjectRole};
use layerfs_history::HistoryCatalogConfig;
use layerfs_persistence::diagnostic::Options;
use layerfs_persistence::{
    CompactRequest, PersistenceConfig, SqliteHandles, SqlitePersistenceProfile,
};
use layerfs_storage::port::PersistenceError;
use layerfs_storage::{Storage, StoragePolicy};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// In the copy: the structural check refused under the limit, then the same
/// once the limit is gone.
fn structure_copy(copy: &thread_limit::Copy) {
    let home = sqlite_fixture_home("structure-watch").expect("the fixture home");
    let file = home.join("store/fx/store.sqlite");
    let before = std::fs::read(&file).unwrap();
    copy.ready();
    copy.limited(format!(
        "{:?} changed={}",
        structure(&file),
        std::fs::read(&file).unwrap() != before
    ));
    copy.restored(format!("{:?}", structure(&file)));
}

/// In the copy: the snapshot refused under the limit, then the same once
/// it is gone.
fn snapshot_copy(copy: &thread_limit::Copy) {
    let token = copy.arg();
    let made = token.join("copy.sqlite");
    let handles = created(&token);
    copy.ready();
    copy.limited(format!(
        "{:?} made={}",
        handles.snapshot(&made).map(|_| ()),
        made.exists()
    ));
    copy.restored(format!(
        "{:?} made={}",
        handles.snapshot(&made).map(|_| ()),
        made.exists()
    ));
}

/// In the copy: the audit refused under the limit, then the same once it is
/// gone.
fn audit_copy(copy: &thread_limit::Copy) {
    let token = copy.arg();
    let _writer = created(&token);
    let reader =
        SqliteHandles::open_read_only(store(&token.join("store.sqlite")), BINDING, CURSOR).unwrap();
    copy.ready();
    copy.limited(format!("{:?}", audit(&reader)));
    copy.restored(format!("{:?}", audit(&reader)));
}

/// A new Store of this file's binding and cursor at `token/store.sqlite`,
/// open for writing.
fn created(token: &Path) -> SqliteHandles {
    std::fs::create_dir_all(token).unwrap();
    SqliteHandles::create(
        store(&token.join("store.sqlite")),
        StoragePolicy::frozen_default(),
        &catalog(),
    )
    .unwrap()
}

fn store(path: &Path) -> PersistenceConfig {
    PersistenceConfig::sqlite(path).with_sqlite_profile(SqlitePersistenceProfile::Normal)
}

fn catalog() -> HistoryCatalogConfig {
    HistoryCatalogConfig {
        binding_key: BINDING.to_vec(),
        cursor_key: CURSOR,
        incarnation: 1,
    }
}

/// The audit under a deadline, which is what starts its watcher.
fn audit(reader: &SqliteHandles) -> Result<(), PersistenceError> {
    let options = Options {
        deadline: Some(Instant::now() + Duration::from_secs(5)),
        ..Options::default()
    };
    reader.diagnose(options, &mut |_| {})
}

/// The doctor's structural check of the fixture under a deadline, which is
/// what starts its watcher.
fn structure(file: &Path) -> Result<(), PersistenceError> {
    let options = Options {
        deadline: Some(Instant::now() + Duration::from_secs(5)),
        ..Options::default()
    };
    layerfs_persistence::diagnostic::sqlite_structure(file, options, &mut |_| {})
}

/// In the copy: a SQLite compaction with a stop flag (which starts the
/// build's stop watcher) of a Store holding a dead pack, refused under the
/// limit, with the files left beside the Store, then the same compaction
/// once the limit is gone.
fn compact_copy(copy: &thread_limit::Copy) {
    let token = copy.arg();
    let file = token.join("store.sqlite");
    let compact = |handles: SqliteHandles| {
        let request = CompactRequest {
            stop: Some(Arc::new(AtomicBool::new(false))),
            ..CompactRequest::default()
        };
        handles
            .compact(&request)
            .map(|receipt| receipt.path.as_str())
    };
    let handles = created(&token);
    dead_pack(&handles);
    copy.ready();
    copy.limited(format!("{:?} files={:?}", compact(handles), files(&token)));
    let handles = SqliteHandles::open_writable(store(&file), BINDING, CURSOR).unwrap();
    copy.restored(format!("{:?}", compact(handles)));
}

/// Saves one whole file no root reaches: a dead pack, which is what makes a
/// compaction rebuild.
fn dead_pack(handles: &SqliteHandles) {
    let object = FinalizedObject::new(
        ObjectRole::WholeFile,
        encode_whole_file_payload(b"a pack no retained root reaches").unwrap(),
    )
    .unwrap();
    let storage = Storage::new(handles.storage.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    save.accept(object).unwrap();
    save.finish().unwrap();
}

/// The names in `folder`, sorted.
fn files(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// A running copy and its folder, which goes once the copy has ended.
struct Denied {
    parent: thread_limit::Parent,
    _token: Token,
}

/// A folder, removed with this value.
struct Token(PathBuf);

impl Drop for Token {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Deref for Denied {
    type Target = thread_limit::Parent;

    fn deref(&self) -> &Self::Target {
        &self.parent
    }
}

impl DerefMut for Denied {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.parent
    }
}

/// The parent's side: a copy at `entry` in `role`, `None` where no limit
/// can be set.
fn denied(role: &str, entry: &str) -> Option<Denied> {
    let token = Token(std::env::temp_dir().join(format!("layerfs-{role}-{}", std::process::id())));
    // what an earlier run of this process id left
    let _ = std::fs::remove_dir_all(&token.0);
    std::fs::create_dir_all(&token.0).unwrap();
    let parent = thread_limit::Parent::start(role, entry, &token.0);
    if parent.is_none() {
        eprintln!("NOT_RUN thread_limit: only Linux, through prlimit, denies a copy its threads");
    }
    parent.map(|parent| Denied {
        parent,
        _token: token,
    })
}

const STRUCTURE: &str =
    "threads::thread_limit_a_structural_check_whose_watcher_did_not_start_is_refused";
const SNAPSHOT: &str =
    "threads::thread_limit_a_snapshot_whose_copy_thread_did_not_start_is_refused";
const AUDIT: &str = "threads::thread_limit_an_audit_whose_watcher_did_not_start_is_refused";
const COMPACT: &str =
    "threads::thread_limit_a_compaction_whose_stop_watcher_did_not_start_is_refused";
const BINDING: &[u8] = b"thread-limit-proof";
const CURSOR: [u8; 32] = [43; 32];

#[test]
fn thread_limit_a_structural_check_whose_watcher_did_not_start_is_refused() {
    if let Some(copy) = thread_limit::copy("structure-watch") {
        return structure_copy(&copy);
    }
    let Some(mut parent) = denied("structure-watch", STRUCTURE) else {
        return;
    };
    parent.deny();
    let line = parent.limited();
    assert_eq!(
        line, "Err(Refused { status: \"Capacity\" }) changed=false",
        "{line}"
    );
    assert_eq!(parent.restored(), "Ok(())");
    parent.finish();
}

#[test]
fn thread_limit_a_snapshot_whose_copy_thread_did_not_start_is_refused() {
    if let Some(copy) = thread_limit::copy("snapshot-copy") {
        return snapshot_copy(&copy);
    }
    let Some(mut parent) = denied("snapshot-copy", SNAPSHOT) else {
        return;
    };
    parent.deny();
    assert_eq!(
        parent.limited(),
        "Err(Refused { status: \"Capacity\" }) made=false"
    );
    assert_eq!(parent.restored(), "Ok(()) made=true");
    parent.finish();
}

#[test]
fn thread_limit_an_audit_whose_watcher_did_not_start_is_refused() {
    if let Some(copy) = thread_limit::copy("audit-watch") {
        return audit_copy(&copy);
    }
    let Some(mut parent) = denied("audit-watch", AUDIT) else {
        return;
    };
    parent.deny();
    assert_eq!(parent.limited(), "Err(Refused { status: \"Capacity\" })");
    assert_eq!(parent.restored(), "Ok(())");
    parent.finish();
}

/// The build's stop watcher (spec F1) starts before the bulk load: a
/// thread the OS refuses answers the Store's own `Capacity`, the run ends
/// before its install and leaves no artifact beside the Store, and the next
/// compaction runs. A bare `spawn` panicked here instead.
#[test]
fn thread_limit_a_compaction_whose_stop_watcher_did_not_start_is_refused() {
    if let Some(copy) = thread_limit::copy("compact-watch") {
        return compact_copy(&copy);
    }
    let Some(mut parent) = denied("compact-watch", COMPACT) else {
        return;
    };
    parent.deny();
    assert_eq!(
        parent.limited(),
        "Err(Capacity(\"persistence\")) files=[\"store.sqlite\", \"store.sqlite.lock\"]"
    );
    assert_eq!(parent.restored(), "Ok(\"rebuild\")");
    parent.finish();
}
