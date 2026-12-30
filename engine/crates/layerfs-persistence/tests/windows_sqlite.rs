//! Opt-in isolated native Store checks. Each test owns a fresh directory
//! and its negative inputs. Stores use Normal. No test reuses an old run.
#![cfg(windows)]

use layerfs_content::filesystem::scope_for_seed;
use layerfs_history::{HistoryCatalog, HistoryCatalogConfig, HistoryError, ReserveRequest};
use layerfs_os::windows_store::Store;
use layerfs_persistence::{
    checked_compact_op_status, CompactRequest, PersistenceConfig, SqliteHandles,
    SqlitePersistenceProfile,
};
use layerfs_storage::port::PersistenceError;
use layerfs_storage::StoragePolicy;
use std::fs;
use std::io::Write;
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

fn assert_lane_free(path: &Path) {
    let writer = Store::open(path)
        .unwrap()
        .writer(false)
        .unwrap()
        .expect("free writer lane");
    assert!(writer.release().is_ok());
}

#[test]
#[ignore = "fresh private NTFS root with inheritable user and SYSTEM access"]
fn seal_returns_the_lane_and_compaction_refuses_before_staging() {
    let root = PathBuf::from(std::env::var_os("LAYERFS_TEST_NTFS_ROOT").unwrap()).join("seal");
    fs::create_dir(&root).unwrap();
    let path = root.join("store.sqlite");
    let open = || {
        SqliteHandles::open_writable(config(&path), &catalog().binding_key, catalog().cursor_key)
            .unwrap()
    };
    let request = ReserveRequest {
        scope: scope_for_seed([31; 32]).object(),
        count: 5,
    };
    let first = create(&path);
    let from = first.history.reserve_inodes(&request).unwrap().start;
    let sealed = first.seal().unwrap();
    assert_eq!(sealed.path, path);
    assert_eq!(sealed.profile, SqlitePersistenceProfile::Normal);
    assert_eq!(sealed.bytes, fs::metadata(&path).unwrap().len());
    assert!(sealed.bytes > 0);
    assert_lane_free(&path);

    let read =
        SqliteHandles::open_read_only(config(&path), &catalog().binding_key, catalog().cursor_key)
            .unwrap();
    assert!(
        matches!(read.seal(), Err(PersistenceError::Refused { status }) if status == "ReadOnly")
    );
    assert_lane_free(&path);

    let mut phases = Vec::new();
    let result = open().compact_observed(
        &CompactRequest {
            op_id: [31; 16],
            ..CompactRequest::default()
        },
        &mut |phase| phases.push(phase),
    );
    assert!(matches!(
        result,
        Err(HistoryError::Unsupported("SQLite Store compaction"))
    ));
    assert!(phases.is_empty());
    assert_lane_free(&path);
    assert!(checked_compact_op_status(&path).unwrap().is_none());
    let entries: Vec<_> = fs::read_dir(&root)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(entries, [path.clone()]);
    let reopened = open();
    assert_normal(&reopened);
    assert_eq!(
        reopened.history.reserve_inodes(&request).unwrap().start,
        from + 5
    );
}

#[test]
#[ignore = "fresh private NTFS root for isolated compaction records"]
fn status_checks_the_installed_receipt_without_claiming_worker_exit() {
    let root = PathBuf::from(std::env::var_os("LAYERFS_TEST_NTFS_ROOT").unwrap()).join("records");
    fs::create_dir(&root).unwrap();
    let op = "ab".repeat(16);
    let digest = "17".repeat(32);
    let record = format!(
        "version=1\nop_id={op}\ngeneration=4\nphase=compact\nstarted_ms=9\n\
         catalog_id=01\nnext_history_serial=1\nnext_pack_id=2\nnext_ordinal=3\n\
         mark_stamp=3\nmark_totals=1,2,3,4\nhistory_rows=1\nlive_heads_digest={digest}\n\
         installed=1\ninstalled_dead=1\ninstalled_logical=2\ninstalled_reusable=3\n\
         installed_shrink=4\ninstalled_peak_temp=5\ninstalled_total=6\ninstalled_kept_dead=7\n\
         installed_kept_delta=8\ninstalled_kept_inode=9\ninstalled_kept_capped=0\n\
         installed_kept_refs={digest}\n"
    );
    let status = |name: &str, body: &str| {
        let marker = root.join(format!("{name}.compact-op"));
        fs::File::create_new(&marker)
            .unwrap()
            .write_all(body.as_bytes())
            .unwrap();
        let result = checked_compact_op_status(&root.join(name));
        assert_eq!(fs::read_to_string(&marker).unwrap(), body);
        result
    };
    let found = status("valid", &record).unwrap().unwrap();
    assert_eq!(found.op_id, [0xab; 16]);
    assert_eq!(found.generation, 4);
    assert_eq!(found.phase, "mark");
    assert!(found.uncertain && !found.returned);
    for (name, key, bad) in [
        ("rows", "history_rows=1", "history_rows=-1"),
        ("bytes", "installed_total=6", "installed_total=oops"),
        ("refs", "installed_kept_refs=", "installed_kept_refs=ff"),
        ("flag", "installed_kept_capped=0", "installed_kept_capped=2"),
    ] {
        let error = status(name, &record.replace(key, bad)).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }
}
