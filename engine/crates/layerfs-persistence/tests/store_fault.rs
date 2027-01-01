//! Injected-panic recovery tests for `layerfs-persistence` (#214),
//! compiled only when the `store-fault` feature is enabled:
//! `cargo test -p layerfs-persistence --features store-fault --test store_fault`
#![cfg(feature = "store-fault")]
#![cfg(any(target_os = "macos", target_os = "linux"))]
#[path = "support/mod.rs"]
mod support;

use layerfs_content::{construct_bytes, read_range};
use layerfs_history::HistoryCatalogConfig;
use layerfs_persistence::internals::checkpointer_failure;
use layerfs_persistence::internals::fault::{arm, arm_error, probes, FaultPoint};
use layerfs_persistence::upgrade::{upgrade_postgresql, UpgradeOutcome, UpgradeRequest};
use layerfs_persistence::{PersistenceConfig, SqliteHandles, SqlitePersistenceProfile, StoreFile};
use layerfs_storage::port::{PackPersistence, Reserve};
use layerfs_storage::{Storage, StoragePolicy};
use layerfs_telemetry::timer::Timing;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use support::pg::fixture::{FixtureDb, SCHEMA};
use support::small_step;
use support::upgrade::SQLITE_FIXTURES;
use support::Temp;

static FAULT_SERIAL: Mutex<()> = Mutex::new(());

fn random_bytes(len: usize) -> Vec<u8> {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.extend_from_slice(&x.to_le_bytes());
    }
    out.truncate(len);
    out
}

fn file_size(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |m| m.len())
}

fn sqlite_store(path: &Path) -> SqliteHandles {
    SqliteHandles::create(
        PersistenceConfig::sqlite(path).with_sqlite_profile(SqlitePersistenceProfile::Normal),
        StoragePolicy::frozen_default(),
        &HistoryCatalogConfig {
            binding_key: b"checkpointer-fault".to_vec(),
            cursor_key: [51; 32],
            incarnation: 1,
        },
    )
    .expect("create Normal SQLite Store")
}

fn save_bytes(storage: &Storage, bytes: &[u8]) {
    let save = storage.begin_save().unwrap();
    Timing::disabled("construct-checkpoint-fault", |scope| {
        construct_bytes(
            storage.policy().construction(),
            &storage.policy().construction().capacities(),
            bytes,
            &mut save.sink(),
            scope.child("content"),
        )
    })
    .0
    .unwrap();
    save.finish().unwrap();
}

fn wait_checkpointer_failure(handles: &SqliteHandles) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some(failure) = handles.checkpoint_failure() {
            return failure;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("checkpoint failure was not recorded")
}

#[test]
fn sqlite_upgrade_panic_stops_watcher_and_releases_writer_lane() {
    let _serial = FAULT_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let temp = Temp::new("sqlite-upgrade-fault");
    let path = small_step::old_copy(temp.path(), SQLITE_FIXTURES[0]);
    let cancel = AtomicBool::new(false);
    let request = UpgradeRequest {
        cancel: &cancel,
        failpoint: None,
    };

    // 1. Panic at the start of the scoped watcher section (`store-fault`).
    let outcome = {
        let _guard = arm(FaultPoint::SqliteUpgrade);
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            small_step::upgrade(&path, &request, &mut |_| {})
        }))
    };
    assert!(
        outcome.is_err(),
        "expected injected panic during sqlite upgrade"
    );

    // 2. Panic inside `transaction` (`phase("convert")`) after `BEGIN IMMEDIATE`
    //    and while the scoped cancel watcher is active.
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        small_step::upgrade(&path, &request, &mut |phase| {
            if phase == "convert" {
                panic!("simulated callback panic during convert");
            }
        })
    }));
    assert!(outcome.is_err(), "expected panic in convert phase callback");

    // Both watcher join and Cleanup Drop (ROLLBACK -> close -> Writer release)
    // must have completed cleanly so the next upgrade immediately succeeds.
    let mut phases = Vec::new();
    let report = small_step::upgrade(&path, &request, &mut |phase| phases.push(phase))
        .expect("Writer lane and Store connection must be released after panic");
    assert_eq!(report.outcome, UpgradeOutcome::Upgraded);
    assert_eq!(phases, ["check", "convert", "verify", "commit"]);
}

#[test]
fn postgresql_upgrade_panic_stops_cancel_watcher() {
    let Some(admin) = support::pg::url() else {
        return;
    };
    let _serial = FAULT_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let db = FixtureDb::restore(&admin, "upgrade_panic_watcher");
    let cancel = AtomicBool::new(false);
    let request = UpgradeRequest {
        cancel: &cancel,
        failpoint: None,
    };
    let outcome = {
        let _guard = arm(FaultPoint::PostgresUpgrade);
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            upgrade_postgresql(&db.url, SCHEMA, &request, &mut |_| {})
        }))
    };
    assert!(
        outcome.is_err(),
        "expected injected panic in PG upgrade scope"
    );

    // Must not hang joining watcher, and the next upgrade finishes cleanly.
    let report = upgrade_postgresql(&db.url, SCHEMA, &request, &mut |_| {})
        .expect("PostgreSQL upgrade succeeds after prior panic");
    assert_eq!(report.outcome, UpgradeOutcome::Upgraded);
}

#[test]
fn sqlite_checkpointer_panic_clears_poison_and_keeps_serving() {
    let _serial = FAULT_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let temp = Temp::new("checkpointer-fault");
    let path = temp.join("store.sqlite");
    let handles = SqliteHandles::create(
        PersistenceConfig::sqlite(&path).with_sqlite_profile(SqlitePersistenceProfile::Normal),
        StoragePolicy::frozen_default(),
        &HistoryCatalogConfig {
            binding_key: b"checkpointer-fault".to_vec(),
            cursor_key: [51; 32],
            incarnation: 1,
        },
    )
    .expect("create Normal SQLite Store");
    let storage = Storage::new(handles.storage.clone()).expect("storage");

    // Write > 4 MiB so `committed()` wakes the checkpointer while `CheckpointPass`
    // is armed. The first pass panics inside `pass` lock, clears poison,
    // records the error, and stays alive for subsequent writes.
    let first = random_bytes(6 << 20);
    {
        let _guard = arm(FaultPoint::CheckpointPass);
        let save = storage.begin_save().unwrap();
        let _ = Timing::disabled("construct-first", |scope| {
            construct_bytes(
                storage.policy().construction(),
                &storage.policy().construction().capacities(),
                &first,
                &mut save.sink(),
                scope.child("content"),
            )
        })
        .0
        .unwrap();
        save.finish().unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        while checkpointer_failure(&handles).is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let recorded = checkpointer_failure(&handles).expect("checkpointer failure recorded");
    assert!(
        recorded.contains("CheckpointPass"),
        "unexpected failure: {recorded}"
    );
    let size_after_panic = file_size(&path);

    // Second write > 4 MiB wakes the SAME surviving checkpointer thread, which
    // now copies accumulated WAL frames into the main Store file.
    let second = random_bytes(16 << 20);
    let save2 = storage.begin_save().unwrap();
    let saved2 = Timing::disabled("construct-second", |scope| {
        construct_bytes(
            storage.policy().construction(),
            &storage.policy().construction().capacities(),
            &second,
            &mut save2.sink(),
            scope.child("content"),
        )
    })
    .0
    .unwrap();
    save2.finish().unwrap();

    let min_growth = 8u64 << 20;
    let deadline = Instant::now() + Duration::from_secs(10);
    while file_size(&path) < size_after_panic + min_growth && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        file_size(&path) >= size_after_panic + min_growth,
        "surviving checkpointer must flush WAL frames to Store file ({} -> {}, expected +{min_growth})",
        size_after_panic,
        file_size(&path),
    );

    let mut read_back = Vec::new();
    Timing::disabled("read-second", |scope| {
        read_range(
            &storage.reader().unwrap(),
            saved2.root,
            0..second.len() as u64,
            &mut read_back,
            scope.child("read"),
        )
    })
    .0
    .unwrap();
    assert!(read_back == second);

    // `hold()` and idle checkpoint must succeed with no poisoned pass mutex.
    assert!(StoreFile::checkpoint(&*handles.storage).unwrap());
    drop(storage);
    drop(handles);
}

#[test]
fn sqlite_checkpointer_records_each_unexpected_operation_error() {
    let _serial = FAULT_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for (point, expected, large) in [
        (FaultPoint::CheckpointPassiveError, "PASSIVE: Unknown", true),
        (
            FaultPoint::CheckpointLaneError,
            "writer lane: Unknown",
            false,
        ),
        (FaultPoint::CheckpointProbeError, "NOOP: Unknown", false),
        (
            FaultPoint::CheckpointWalError,
            "WAL metadata: Unknown",
            false,
        ),
        (
            FaultPoint::CheckpointArmError,
            "checkpoint_fullfsync=1: Unknown",
            false,
        ),
        (
            FaultPoint::CheckpointThresholdError,
            "threshold metadata: Unknown",
            true,
        ),
    ] {
        let temp = Temp::new("checkpointer-operation-error");
        let path = temp.join("store.sqlite");
        let handles = sqlite_store(&path);
        let storage = Storage::new(handles.storage.clone()).expect("storage");
        let _guard = arm_error(point);
        let bytes = random_bytes(if large { 2 << 20 } else { 64 * 1024 });
        save_bytes(&storage, &bytes);
        let recorded = wait_checkpointer_failure(&handles);
        assert!(
            recorded.contains(expected),
            "{point:?}: expected {expected:?}, got {recorded:?}"
        );
        // The maintenance failure is visible without changing an acknowledged
        // Commit, and it leaves neither the pass mutex nor writer lane held.
        assert!(StoreFile::checkpoint(&*handles.storage).unwrap());
    }
}

/// Each write probes the log with NOOP. A probe that read a half-written
/// wal-index header would take SQLite's WAL write lock for the re-read, and
/// the next `BEGIN IMMEDIATE` would wait for it. No commit writes that header
/// while the writer that probes holds the lane, so the probe must run before
/// the lane goes: a write that returns has probed, and inside it.
#[test]
fn sqlite_each_write_probes_the_log_inside_its_writer_lane() {
    let _serial = FAULT_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let temp = Temp::new("checkpointer-probe-lane");
    let handles = sqlite_store(&temp.join("store.sqlite"));
    for write in 0..64 {
        let [inside, outside] = probes();
        handles
            .storage
            .reserve(Reserve {
                packs: 1,
                ordinals: 0,
            })
            .unwrap();
        assert_eq!(probes(), [inside + 1, outside], "write {write}");
    }
    assert!(handles.checkpoint_failure().is_none());
}

#[test]
fn sqlite_idle_passive_precedes_writer_lane() {
    let _serial = FAULT_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let temp = Temp::new("checkpointer-idle-passive-before-lane");
    let path = temp.join("store.sqlite");
    let handles = sqlite_store(&path);
    let storage = Storage::new(handles.storage.clone()).expect("storage");
    let _passive = arm_error(FaultPoint::CheckpointPassiveError);
    let _lane = arm_error(FaultPoint::CheckpointLaneError);
    save_bytes(&storage, &random_bytes(64 * 1024));
    let recorded = wait_checkpointer_failure(&handles);
    assert!(recorded.contains("PASSIVE: Unknown"), "{recorded}");
    assert!(
        !recorded.contains("writer lane"),
        "PASSIVE must run before lane acquisition: {recorded}"
    );
}

#[test]
fn sqlite_idle_checkpoint_preserves_truncate_and_restore_errors() {
    let _serial = FAULT_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let temp = Temp::new("checkpointer-truncate-restore-error");
    let path = temp.join("store.sqlite");
    let handles = sqlite_store(&path);
    let storage = Storage::new(handles.storage.clone()).expect("storage");
    let _truncate = arm_error(FaultPoint::CheckpointTruncateError);
    let _restore = arm_error(FaultPoint::CheckpointRestoreError);
    save_bytes(&storage, &random_bytes(64 * 1024));
    let recorded = wait_checkpointer_failure(&handles);
    assert!(recorded.contains("TRUNCATE: Unknown"), "{recorded}");
    assert!(
        recorded.contains("checkpoint_fullfsync=0: Unknown"),
        "{recorded}"
    );
    assert!(StoreFile::checkpoint(&*handles.storage).unwrap());
}

#[test]
fn sqlite_idle_checkpoint_restores_fullfsync_while_unwinding() {
    let _serial = FAULT_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let temp = Temp::new("checkpointer-idle-panic-restore-error");
    let path = temp.join("store.sqlite");
    let handles = sqlite_store(&path);
    let storage = Storage::new(handles.storage.clone()).expect("storage");
    let _panic = arm(FaultPoint::CheckpointIdle);
    let _restore = arm_error(FaultPoint::CheckpointRestoreError);
    save_bytes(&storage, &random_bytes(64 * 1024));
    let recorded = wait_checkpointer_failure(&handles);
    assert!(recorded.contains("CheckpointIdle"), "{recorded}");
    assert!(
        recorded.contains("checkpoint_fullfsync=0: Unknown"),
        "restore must run during unwind: {recorded}"
    );
    assert!(StoreFile::checkpoint(&*handles.storage).unwrap());
}
