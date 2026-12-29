//! Opt-in isolated native Store checks. This owns a fresh NTFS directory,
//! one Normal Store and its negative inputs. It never reuses an old run.
#![cfg(windows)]

use layerfs_content::filesystem::scope_for_seed;
use layerfs_history::{HistoryCatalog, HistoryCatalogConfig, ReserveRequest};
use layerfs_persistence::{PersistenceConfig, SqliteHandles, SqlitePersistenceProfile};
use layerfs_storage::StoragePolicy;
use std::fs;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

fn config(path: &Path) -> PersistenceConfig {
    let mut selection = PersistenceConfig::sqlite(path);
    selection.sqlite_profile = SqlitePersistenceProfile::Normal;
    selection
}

fn catalog() -> HistoryCatalogConfig {
    HistoryCatalogConfig {
        binding_key: b"windows-ntfs-test".to_vec(),
        cursor_key: [8; 32],
        incarnation: 1,
    }
}

fn assert_normal(handles: &SqliteHandles) {
    let facts = handles.profile();
    assert_eq!(facts.persistence, SqlitePersistenceProfile::Normal);
    assert_eq!(facts.identity, "sqlite-wal-normal-v2");
    assert_eq!(facts.journal_mode, "wal");
    assert_eq!(facts.synchronous, 1);
    assert_eq!(facts.wal_autocheckpoint, 0);
    assert_eq!(facts.busy_timeout, 0);
    assert!(handles.checkpoint_failure().is_none());
}

fn create(path: &Path) -> SqliteHandles {
    SqliteHandles::create(config(path), StoragePolicy::frozen_default(), &catalog()).unwrap()
}

#[test]
#[ignore = "fresh private NTFS root with inheritable user and SYSTEM access"]
fn normal_create_reopen_and_refusals() {
    let root = PathBuf::from(std::env::var_os("LAYERFS_TEST_NTFS_ROOT").unwrap());
    let store = root.join("sqlite");
    fs::create_dir(&store).unwrap();
    let path = store.join("store.sqlite");
    let open = || {
        SqliteHandles::open_writable(config(&path), &catalog().binding_key, catalog().cursor_key)
    };
    let record = ReserveRequest {
        scope: scope_for_seed([24; 32]).object(),
        count: 7,
    };
    let first = create(&path);
    assert_normal(&first);
    let from = first.history.reserve_inodes(&record).unwrap().start;
    assert!(store.join("store.sqlite-wal").is_file());
    assert!(store.join("store.sqlite-shm").is_file());
    let second = open().unwrap();
    assert_normal(&second);
    let next = second.history.reserve_inodes(&record).unwrap().start;
    assert_eq!(next, from + 7);
    let read =
        SqliteHandles::open_read_only(config(&path), &catalog().binding_key, catalog().cursor_key)
            .unwrap();
    assert_normal(&read);
    assert!(read.history.reserve_inodes(&record).is_err());
    assert!(fs::rename(&path, store.join("foreign")).is_err());
    drop((read, first, second));
    let latest = open().unwrap();
    assert_normal(&latest);
    assert_eq!(
        latest.history.reserve_inodes(&record).unwrap().start,
        next + 7
    );
    drop(latest);
    println!("CHECK Normal WAL synchronous=1, no busy handler, separate connections and reopen");

    let gate = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&path)
        .unwrap();
    // SQLite may open read-only after being refused write access. The
    // application must reject either kind of failed writable admission.
    assert!(open().is_err());
    drop(gate);
    let original = fs::read(&path).unwrap();
    assert!(!original.is_empty());
    fs::hard_link(&path, store.join("other-name")).unwrap();
    assert!(open().is_err());
    assert_eq!(fs::read(&path).unwrap(), original);

    let orphan = store.join("fresh.sqlite-wal");
    fs::File::create_new(&orphan).unwrap();
    let other = store.join("fresh.sqlite");
    assert!(
        SqliteHandles::create(config(&other), StoragePolicy::frozen_default(), &catalog()).is_err()
    );
    assert!(!other.exists());
    assert!(orphan.is_file());
    println!("CHECK denied writable open, linked Store and leftover WAL refused without removal");
}
