//! Reads on other connections refuse no write. SQLite starts every read, and
//! every checkpoint, by reading the wal-index header; a read that meets a
//! commit writing that header takes the WAL write lock for its re-read, and
//! the next `BEGIN IMMEDIATE` finds it taken.
#![cfg(any(target_os = "macos", target_os = "linux"))]
use crate::support::Temp;
use layerfs_history::HistoryCatalogConfig;
use layerfs_persistence::{PersistenceConfig, SqliteHandles, SqlitePersistenceProfile, StoreFile};
use layerfs_storage::port::{PackPersistence, PersistenceError, Reserve};
use layerfs_storage::StoragePolicy;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const BINDING: &[u8] = b"reads-beside-writes";
const CURSOR: [u8; 32] = [51; 32];

fn config(path: &Path) -> PersistenceConfig {
    PersistenceConfig::sqlite(path).with_sqlite_profile(SqlitePersistenceProfile::Normal)
}

fn create(path: &Path) -> SqliteHandles {
    SqliteHandles::create(
        config(path),
        StoragePolicy::frozen_default(),
        &HistoryCatalogConfig {
            binding_key: BINDING.to_vec(),
            cursor_key: CURSOR,
            incarnation: 1,
        },
    )
    .unwrap()
}

/// One small write transaction.
fn write(handles: &SqliteHandles) -> Result<(), PersistenceError> {
    let one = Reserve {
        packs: 1,
        ordinals: 0,
    };
    handles.storage.reserve(one).map(|_| ())
}

/// Stops the readers when the writer ends, by a panic too.
struct Stop<'a>(&'a AtomicBool);
impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// One writer beside four read-only connections. Without the wait at `BEGIN`,
/// 28 to 1,054 of these 30,000 writes were refused `Busy`.
fn reads_beside_writes(writes: usize) {
    let temp = Temp::new("reads-beside-writes");
    let path = temp.join("store.sqlite");
    let handles = create(&path);
    let readers: Vec<_> = (0..4)
        .map(|_| SqliteHandles::open_read_only(config(&path), BINDING, CURSOR).unwrap())
        .collect();
    let stop = AtomicBool::new(false);
    let refused = std::thread::scope(|scope| {
        let stopped = Stop(&stop);
        for reader in &readers {
            let stop = &stop;
            scope.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    reader.storage.policy().unwrap();
                }
            });
        }
        let refused: Vec<_> = (0..writes)
            .filter_map(|n| write(&handles).err().map(|error| (n, error)))
            .collect();
        drop(stopped);
        refused
    });
    assert!(refused.is_empty(), "{} refused: {refused:?}", refused.len());
}

#[test]
fn reads_on_other_connections_refuse_no_write() {
    reads_beside_writes(4_096);
}

#[test]
#[ignore = "load: tools/run_tests.py load"]
fn reads_on_other_connections_refuse_no_write_stress() {
    reads_beside_writes(30_000);
}

/// A lock that is not let go within the bound, held here by a connection that
/// bypasses the writer lane, is still an exact `Busy` with nothing written,
/// and the next write runs. The bound holds for that `BEGIN` alone: another
/// statement of the same session that meets the lock is refused at once.
#[test]
fn a_write_lock_held_past_the_bound_is_still_busy() {
    let temp = Temp::new("reads-beside-writes-held");
    let path = temp.join("store.sqlite");
    let handles = create(&path);
    let other = rusqlite::Connection::open(&path).unwrap();
    write(&handles).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let begun = Instant::now();
    assert!(matches!(write(&handles), Err(PersistenceError::Busy)));
    let waited = begun.elapsed();
    assert!(
        (Duration::from_millis(900)..Duration::from_secs(10)).contains(&waited),
        "waited {waited:?}"
    );
    // The session's connection again, whose TRUNCATE needs the held lock.
    let begun = Instant::now();
    assert!(!handles.storage.checkpoint().unwrap(), "busy: left");
    let waited = begun.elapsed();
    assert!(waited < Duration::from_millis(900), "waited {waited:?}");
    other.execute_batch("ROLLBACK").unwrap();
    write(&handles).unwrap();
}
