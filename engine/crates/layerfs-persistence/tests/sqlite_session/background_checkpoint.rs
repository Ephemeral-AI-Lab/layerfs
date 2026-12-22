//! A Normal session's checkpoint thread (owner approval,
//! 2026-11-07; Normal since 2026-11-17): COMMIT does not checkpoint
//! (`wal_autocheckpoint=0`). The thread copies a log over its adaptive
//! threshold while the session stays open and truncates it after a quiet
//! period, without an explicit idle checkpoint, seal or close. Routine passes
//! sync with plain fsync; automatic idle PASSIVE and TRUNCATE checkpoints and
//! explicit idle TRUNCATE checkpoints use `checkpoint_fullfsync=1`.
#![cfg(any(target_os = "macos", target_os = "linux"))]
use crate::support;

use layerfs_content::{construct_bytes, read_range, ObjectId};
use layerfs_history::{HistoryCatalog, HistoryCatalogConfig};
use layerfs_persistence::{PersistenceConfig, SqliteHandles, SqlitePersistenceProfile, StoreFile};
use layerfs_storage::port::{PackPersistence, Reserve};
use layerfs_storage::{Storage, StoragePolicy};
use layerfs_telemetry::timer::Timing;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use support::Temp;

const BYTES: usize = 24 << 20;

fn create(path: &Path, profile: SqlitePersistenceProfile) -> SqliteHandles {
    SqliteHandles::create(
        PersistenceConfig::sqlite(path).with_sqlite_profile(profile),
        StoragePolicy::frozen_default(),
        &HistoryCatalogConfig {
            binding_key: b"background-checkpoint".to_vec(),
            cursor_key: [47; 32],
            incarnation: 1,
        },
    )
    .unwrap()
}

/// Incompressible bytes, so the Store file must grow by about their length.
fn random(len: usize) -> Vec<u8> {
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

fn save(storage: &Storage, bytes: &[u8]) -> ObjectId {
    let save = storage.begin_save().unwrap();
    let root = Timing::disabled("construct", |scope| {
        construct_bytes(
            storage.policy().construction(),
            &storage.policy().construction().capacities(),
            bytes,
            &mut save.sink(),
            scope.child("content"),
        )
    })
    .0
    .unwrap()
    .root;
    save.finish().unwrap();
    root
}

fn read(storage: &Storage, id: ObjectId, len: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    Timing::disabled("read", |scope| {
        read_range(
            &storage.reader().unwrap(),
            id,
            0..len as u64,
            &mut bytes,
            scope.child("read"),
        )
    })
    .0
    .unwrap();
    bytes
}

fn size(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |m| m.len())
}

fn wal_path(path: &Path) -> PathBuf {
    let mut wal = path.as_os_str().to_os_string();
    wal.push("-wal");
    PathBuf::from(wal)
}

fn wait_until(timeout: Duration, mut ready: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while !ready() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    ready()
}

fn reader_in_the_log(path: &Path) -> rusqlite::Connection {
    let reader = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let _: i64 = reader
        .query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get(0))
        .unwrap();
    reader
}

fn checkpoint_counts(path: &Path) -> (i64, i64, i64) {
    rusqlite::Connection::open(path)
        .unwrap()
        .query_row("PRAGMA wal_checkpoint(NOOP)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .unwrap()
}

/// The Store profile: the session and its checkpoint thread run at
/// `synchronous=1` (NORMAL), and the log is still copied off the commit path.
#[test]
fn a_normal_session_copies_its_log_with_normal_synchronization() {
    copied(SqlitePersistenceProfile::Normal, 1);
}

fn copied(profile: SqlitePersistenceProfile, synchronous: i64) {
    let temp = Temp::new("background-checkpoint");
    let path = temp.join("store.sqlite");
    let handles = create(&path, profile);
    assert_eq!(handles.profile().persistence, profile);
    assert_eq!(handles.profile().journal_mode, "wal");
    assert_eq!(handles.profile().synchronous, synchronous);
    assert_eq!(handles.profile().fullfsync, 0);
    assert_eq!(handles.profile().wal_autocheckpoint, 0);
    // Routine passes run on the checkpoint thread's connection with plain
    // fsync. An automatic idle TRUNCATE temporarily changes that connection
    // to F_FULLFSYNC on macOS and restores this setting before another pass.
    assert_eq!(handles.profile().checkpoint_fullfsync, 1);
    assert_eq!(
        handles.profile().checkpoint_thread_checkpoint_fullfsync,
        Some(0)
    );
    let storage = Storage::new(handles.storage.clone()).unwrap();
    let bytes = random(BYTES);
    let root = save(&storage, &bytes);
    // Readiness wait, bounded: the thread copies the log while nothing else
    // runs; no explicit idle checkpoint, seal or close is called here.
    assert!(
        wait_until(Duration::from_secs(10), || size(&path) >= BYTES as u64),
        "the Store file holds the saved pages: {} bytes",
        size(&path)
    );
    assert!(read(&storage, root, BYTES) == bytes);
    // Once committed writes stop, the same live session truncates its log.
    let wal = wal_path(&path);
    assert!(
        wait_until(Duration::from_secs(10), || size(&wal) == 0),
        "the quiet checkpoint truncates the log: {} bytes remain",
        size(&wal)
    );
    assert!(StoreFile::checkpoint(&*handles.storage).unwrap());
    assert_eq!(size(&wal), 0);
    drop(storage);
    drop(handles);
    // The last close leaves no log behind.
    assert_eq!(size(&wal), 0);
}

#[test]
fn a_small_store_uses_a_sub_four_mib_passive_threshold() {
    let temp = Temp::new("background-checkpoint-adaptive");
    let path = temp.join("store.sqlite");
    let handles = create(&path, SqlitePersistenceProfile::Normal);
    let storage = Storage::new(handles.storage.clone()).unwrap();
    // Heartbeat writes keep the quiet period from expiring, so neither idle
    // pass runs, and their payloads stay far below the routine threshold.
    // The reader begins after the measured save: it keeps the log from being
    // truncated, not any of the save's frames from being copied.
    let (stop_tx, stop_rx) = std::sync::mpsc::channel();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let heartbeat = {
        let provider = handles.storage.clone();
        std::thread::spawn(move || {
            let storage = Storage::new(provider).unwrap();
            save(&storage, b"heartbeat-ready");
            ready_tx.send(()).unwrap();
            let mut sequence = 0u64;
            while matches!(
                stop_rx.recv_timeout(Duration::from_millis(50)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ) {
                sequence += 1;
                save(&storage, &sequence.to_le_bytes());
            }
        })
    };
    ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let before = size(&path);
    let bytes = random(2 << 20);
    let root = save(&storage, &bytes);
    let reader = reader_in_the_log(&path);
    // A new Store has no free pages, so the save's pages can only reach the
    // main file by extending it. With the fixed 4 MiB trigger they stayed in
    // the log while the heartbeat ran; this Store's 512 KiB threshold copies
    // them now. The file is polled by length only: a NOOP from another
    // connection could itself make a heartbeat write fail `Busy`.
    assert!(
        wait_until(Duration::from_secs(5), || size(&path) >= before + (3 << 19)),
        "the routine pass copies the save: {} bytes, {before} before it",
        size(&path)
    );
    stop_tx.send(()).unwrap();
    heartbeat.join().unwrap();
    assert!(size(&wal_path(&path)) > 0, "the reader prevents TRUNCATE");
    assert_eq!(read(&storage, root, bytes.len()), bytes);
    drop(reader);
    save(
        &storage,
        b"writes after the reader start a new quiet period",
    );
    assert!(wait_until(Duration::from_secs(5), || {
        size(&wal_path(&path)) == 0
    }));
}

#[test]
fn automatic_idle_checkpoints_do_not_disturb_concurrent_saves() {
    let temp = Temp::new("background-checkpoint-burst");
    let path = temp.join("store.sqlite");
    let handles = create(&path, SqlitePersistenceProfile::Normal);
    let reader = reader_in_the_log(&path);
    let mut workers = Vec::new();
    for writer in 0..4u8 {
        let provider = handles.storage.clone();
        workers.push(std::thread::spawn(move || {
            let storage = Storage::new(provider).unwrap();
            let mut saved = Vec::new();
            for sequence in 0..8u8 {
                let mut bytes = random(64 * 1024);
                bytes[0] = writer;
                bytes[1] = sequence;
                saved.push(save(&storage, &bytes));
            }
            saved
        }));
    }
    let saved: Vec<_> = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .collect();
    // A reader made the quiet attempts busy without disturbing any writer.
    // A later write supplies a fresh quiet period after that reader leaves.
    drop(reader);
    let storage = Storage::new(handles.storage.clone()).unwrap();
    save(&storage, b"final write");
    assert!(wait_until(Duration::from_secs(5), || {
        size(&wal_path(&path)) == 0
    }));
    assert!(
        handles.checkpoint_failure().is_none(),
        "expected contention must not record a failure"
    );
    for (writer, ids) in saved.into_iter().enumerate() {
        for (sequence, id) in ids.into_iter().enumerate() {
            let mut expected = random(64 * 1024);
            expected[0] = writer as u8;
            expected[1] = sequence as u8;
            assert_eq!(read(&storage, id, expected.len()), expected);
        }
    }
}

/// Back-to-back writes each probe the log with NOOP. A probe that read a
/// half-written wal-index header would take SQLite's WAL write lock for the
/// re-read, and the next `BEGIN IMMEDIATE`, which has no busy handler, would
/// fail `Busy`; each probe runs under its own writer's turn and lane, where no
/// laned commit writes that header. An 8 MiB Store sets the routine threshold
/// to 4 MiB and an explicit TRUNCATE every 64 writes keeps the log under it,
/// so no routine PASSIVE runs and only the probes meet the writes.
#[test]
fn back_to_back_writes_meet_no_busy_from_the_log_probe() {
    let temp = Temp::new("background-checkpoint-probe");
    let path = temp.join("store.sqlite");
    let handles = create(&path, SqlitePersistenceProfile::Normal);
    let storage = Storage::new(handles.storage.clone()).unwrap();
    save(&storage, &random(8 << 20));
    for write in 0..100_000u32 {
        if let Err(error) = handles.storage.reserve(Reserve {
            packs: 1,
            ordinals: 0,
        }) {
            panic!("write {write}: {error:?}");
        }
        if write % 64 == 63 {
            // A held lane or a busy reader leaves the log; that is expected.
            handles.storage.checkpoint().unwrap();
        }
    }
    assert!(handles.checkpoint_failure().is_none());
}

/// #1414: the quiet pass copies nothing while a writer holds the lane, since
/// that writer may be writing the wal-index header the pass would re-read
/// under SQLite's write lock. A free lane alone starts no pass: this session's
/// next committed write starts another quiet period, and that pass empties
/// the log.
#[test]
fn the_quiet_pass_leaves_the_log_to_a_writer_in_the_lane() {
    let temp = Temp::new("background-checkpoint-laned");
    let path = temp.join("store.sqlite");
    let handles = create(&path, SqlitePersistenceProfile::Normal);
    let storage = Storage::new(handles.storage.clone()).unwrap();
    let other = SqliteHandles::open_writable(
        PersistenceConfig::sqlite(&path).with_sqlite_profile(SqlitePersistenceProfile::Normal),
        b"background-checkpoint",
        [47; 32],
    )
    .unwrap();
    // On a stalled host the quiet pass can come before the lane is taken;
    // another write then starts another quiet period.
    let held = (0..20u8).find_map(|n| {
        save(&storage, &[n; 4096]);
        let lane = other.history.publish_lane().unwrap();
        let (_, log, checkpointed) = checkpoint_counts(&path);
        (checkpointed < log).then_some((lane, log, checkpointed))
    });
    let (lane, log, checkpointed) = held.expect("a log the quiet pass has not copied");
    std::thread::sleep(Duration::from_millis(750));
    assert_eq!(checkpoint_counts(&path), (0, log, checkpointed));
    drop(lane);
    save(&storage, b"the next write");
    assert!(wait_until(Duration::from_secs(5), || {
        size(&wal_path(&path)) == 0
    }));
    assert!(handles.checkpoint_failure().is_none());
}

/// A read commits nothing to the log, so reads polled faster than the quiet
/// period must not keep postponing the automatic idle TRUNCATE. Each read is
/// a short transaction on the same session; one that overlaps the TRUNCATE
/// attempt would leave the log, so the reads stay small and 50 ms apart.
#[test]
fn polling_reads_do_not_postpone_the_quiet_truncate() {
    let temp = Temp::new("background-checkpoint-reads");
    let path = temp.join("store.sqlite");
    let handles = create(&path, SqlitePersistenceProfile::Normal);
    let storage = Storage::new(handles.storage.clone()).unwrap();
    let bytes = random(4 << 10);
    let root = save(&storage, &bytes);
    let wal = wal_path(&path);
    let deadline = Instant::now() + Duration::from_secs(10);
    while size(&wal) != 0 && Instant::now() < deadline {
        // A fresh Storage has no cached pack, so each read reaches the session.
        let fresh = Storage::new(handles.storage.clone()).unwrap();
        assert!(read(&fresh, root, bytes.len()) == bytes);
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(size(&wal), 0, "polling reads kept the log");
}

/// Writers that keep this Session's queue occupied still have the log copied
/// while they write: each write counts the log under its own turn and lane,
/// so the routine pass never waits for the queue to empty. `Busy` from a
/// writer meeting that unlaned PASSIVE is the documented known limit and is
/// not what this test checks.
#[test]
fn queued_writers_do_not_starve_routine_checkpoints() {
    let temp = Temp::new("background-checkpoint-queued");
    let path = temp.join("store.sqlite");
    let handles = create(&path, SqlitePersistenceProfile::Normal);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for _ in 0..5_000 {
                    match handles.storage.reserve(Reserve {
                        packs: 1,
                        ordinals: 0,
                    }) {
                        Ok(_) | Err(layerfs_storage::port::PersistenceError::Busy) => {}
                        Err(error) => panic!("reserve: {error:?}"),
                    }
                }
            });
        }
    });
    // Read at once, well inside the 250 ms quiet period, so only routine
    // passes made while the writers queued can have copied these frames; no
    // writer is left for this NOOP to meet. Starved, what is left uncopied is
    // the whole burst, tens of MiB; copied, it stays near the threshold.
    let (_, log, checkpointed) = checkpoint_counts(&path);
    let page: i64 = rusqlite::Connection::open(&path)
        .unwrap()
        .query_row("PRAGMA page_size", [], |row| row.get(0))
        .unwrap();
    assert!(
        (log - checkpointed) * page <= 8 << 20,
        "{checkpointed} of {log} log frames copied while writers queued"
    );
    assert!(handles.checkpoint_failure().is_none());
}
