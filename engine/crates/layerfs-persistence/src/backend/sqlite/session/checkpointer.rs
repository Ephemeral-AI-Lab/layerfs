//! A Normal Store's WAL checkpoints, off the commit path (owner
//! approval, 2026-11-07). The writing connection runs with
//! `wal_autocheckpoint=0`, so a COMMIT only appends its frames to the log.
//! Before it lets the writer lane go, the committing writer reads `log` and
//! `checkpointed` with `PRAGMA wal_checkpoint(NOOP)` on its own connection
//! ([`probe`]) and hands them to this session's checkpoint thread once its
//! turn ends. The thread copies the log into the Store file with
//! `PRAGMA wal_checkpoint(PASSIVE)` on its own connection once the uncopied
//! bytes pass an adaptive threshold between 512 KiB and 4 MiB. A passive
//! checkpoint never waits and takes no lock a writer holds for its whole
//! transaction.
//!
//! Any checkpoint, NOOP included, reads the wal-index header; when that read
//! meets a commit's half-written header, SQLite takes the WAL write lock for
//! the re-read, and a writer's `BEGIN IMMEDIATE` in that instant waits for it
//! (`Transaction::begin_write`). The probe runs after every write, so it runs
//! where no laned commit can be writing that header: under the writer's own
//! turn and lane. Counting there, not on the thread, also keeps the decision
//! independent of how many of the session's writers are queued.
//!
//! After 250 ms without a committed write, the thread finds the writer lane
//! free (a held one ends the attempt: a commit may be writing the header),
//! makes a PASSIVE attempt without it, then takes the lane without waiting for
//! one `PRAGMA wal_checkpoint(TRUNCATE)` attempt.
//! A held lane or reader leaves the frames valid and the log as it is; a later
//! committed write starts a new maintenance cycle, not a replay of the failed
//! checkpoint. The session stays open throughout.
//! Expected lane or reader contention defers maintenance without an error.
//! Metadata, SQL, decoding and restoration failures are recorded with their
//! operation and remain visible through `SqliteHandles::checkpoint_failure`;
//! they do not retroactively change an acknowledged Commit.
use super::{query, rows};
use crate::backend::sqlite::lane::writer_admission::Writer;
use crate::backend::{error::BackendError, seam::Record};
use rusqlite::{Connection, OpenFlags};
use std::cell::RefCell;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

/// Upper bound for the log threshold: `journal_size_limit`.
const MAX_LOG_BYTES: u64 = 4_194_304;
/// Lower bound for small Stores, so their log does not dwarf the main file.
const MIN_LOG_BYTES: u64 = 512 * 1024;
/// Committed-write quiet period before the one idle TRUNCATE attempt.
const IDLE_QUIET: Duration = Duration::from_millis(250);

macro_rules! injected {
    ($operation:expr, $point:ident) => {{
        let result = $operation;
        #[cfg(feature = "store-fault")]
        let result = if crate::backend::fault::error(crate::backend::fault::FaultPoint::$point) {
            Err(BackendError::Unknown)
        } else {
            result
        };
        result
    }};
}

/// Half the main file's size, clamped to the routine-pass bounds.
fn log_threshold(path: &Path) -> Result<u64, BackendError> {
    let metadata = std::fs::metadata(path).map_err(|_| BackendError::Integrity)?;
    Ok((metadata.len() / 2).clamp(MIN_LOG_BYTES, MAX_LOG_BYTES))
}

pub(crate) struct Checkpointer {
    /// Held by the thread for one pass, and by an explicit idle checkpoint.
    pass: Arc<Mutex<()>>,
    /// Set once the session's own connection was closed under quarantine
    /// (finding #2): this connection may then be SQLite's last, and it closes
    /// without the lane, so it must not checkpoint or remove `-wal`/`-shm`.
    quiet: Arc<AtomicBool>,
    /// Last panic/disconnect failure observed from the checkpoint thread.
    failure: Arc<Mutex<Option<String>>>,
    /// The frame counts the latest write read under its turn and lane.
    counted: Arc<Mutex<Option<CheckpointOutcome>>>,
    wake: Option<mpsc::SyncSender<()>>,
    thread: Option<JoinHandle<()>>,
}

fn record_failure(slot: &Mutex<Option<String>>, message: String) {
    slot.clear_poison();
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(message);
}

fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("SQLite WAL checkpoint panicked")
        .to_owned()
}

#[derive(Clone, Copy)]
pub(crate) struct CheckpointOutcome {
    busy: i64,
    log: i64,
    checkpointed: i64,
}

impl CheckpointOutcome {
    /// Bytes not yet copied into the main file. Expected contention supplies
    /// no usable counts and therefore no threshold decision.
    fn uncopied_bytes(self, page_size: u64) -> Result<Option<u64>, String> {
        if self.busy != 0 {
            return Ok(None);
        }
        if self.log < 0 || self.checkpointed < 0 {
            return Err(format!(
                "invalid frames: log={}, checkpointed={}",
                self.log, self.checkpointed
            ));
        }
        // NOOP deliberately holds no checkpoint lock. Another process can
        // checkpoint or restart the WAL between SQLite's cached mxFrame and
        // shared nBackfill reads; skip this cycle rather than record a false
        // maintenance failure. The next committed write supplies a new probe.
        if self.checkpointed > self.log {
            return Ok(None);
        }
        Ok(Some((self.log - self.checkpointed) as u64 * page_size))
    }
}

/// A checkpoint result row reports expected reader/writer contention in its
/// `busy` column. SQL `Busy` is the same definite no-progress outcome; every
/// other error and a malformed result is an unexpected maintenance failure.
fn checkpoint_result(
    operation: &str,
    result: Result<Vec<Record>, BackendError>,
) -> Result<CheckpointOutcome, String> {
    let outcome = match result {
        Ok(rows) => {
            let row = rows
                .first()
                .ok_or(BackendError::Integrity)
                .map_err(|error| format!("{operation} result: {error:?}"))?;
            CheckpointOutcome {
                busy: row
                    .get::<i64>(0)
                    .map_err(|error| format!("{operation} result: {error:?}"))?,
                log: row
                    .get::<i64>(1)
                    .map_err(|error| format!("{operation} result: {error:?}"))?,
                checkpointed: row
                    .get::<i64>(2)
                    .map_err(|error| format!("{operation} result: {error:?}"))?,
            }
        }
        Err(BackendError::Busy) => {
            return Ok(CheckpointOutcome {
                busy: 1,
                log: 0,
                checkpointed: 0,
            });
        }
        Err(error) => return Err(format!("{operation}: {error:?}")),
    };
    match outcome.busy {
        0 | 1 => Ok(outcome),
        _ => Err(format!("{operation} result: invalid busy={}", outcome.busy)),
    }
}

/// Reads `log` and `checkpointed` with `PRAGMA wal_checkpoint(NOOP)` on a
/// writable session's own connection, right after its COMMIT and before it
/// lets the writer lane go (`Session::run_decided`). No laned commit can be
/// writing the wal-index header then, so this read cannot make a later
/// `BEGIN IMMEDIATE` wait. NOOP copies, waits and syncs nothing. Its
/// statement is maintenance, not the Commit's work: it is not counted in the
/// session's `SqlWork`.
pub(crate) fn probe(connection: &Connection) -> Result<CheckpointOutcome, String> {
    #[cfg(feature = "store-fault")]
    crate::backend::fault::probed(
        connection
            .path()
            .is_some_and(|path| matches!(Writer::try_acquire(Path::new(path)), Ok(None))),
    );
    let work = RefCell::new(super::connection::SqlWork::default());
    checkpoint_result(
        "NOOP",
        injected!(
            query::run(connection, "PRAGMA wal_checkpoint(NOOP)", vec![], &work),
            CheckpointProbeError
        ),
    )
}

/// Restores the checkpoint connection's ordinary-pass sync mode before the
/// writer lane or pass guard is released, including during an unwind. A
/// restoration failure is returned to the outer operation for recording.
struct FullfsyncRestore<'a> {
    connection: &'a Connection,
    work: &'a RefCell<super::connection::SqlWork>,
    error: &'a RefCell<Option<String>>,
    // Field drop follows this guard's Drop, so the lane is released only
    // after the restoration attempt, including unwind and restoration error.
    writer: Option<Writer>,
}

impl Drop for FullfsyncRestore<'_> {
    fn drop(&mut self) {
        let restored = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            injected!(
                query::run(
                    self.connection,
                    "PRAGMA checkpoint_fullfsync=0",
                    vec![],
                    self.work,
                ),
                CheckpointRestoreError
            )
        }));
        let error = match restored {
            Ok(Ok(_)) => return,
            Ok(Err(error)) => format!("checkpoint_fullfsync=0: {error:?}"),
            Err(panic) => format!("checkpoint_fullfsync=0 panic: {}", panic_message(&*panic)),
        };
        *self.error.borrow_mut() = Some(error);
    }
}

fn record_unwind_failure(
    slot: &Mutex<Option<String>>,
    operation: &str,
    outcome: Result<Result<(), String>, Box<dyn std::any::Any + Send>>,
    restore_error: Option<String>,
) {
    let operation_error = match outcome {
        Ok(result) => result,
        Err(panic) => Err(format!("{operation} panic: {}", panic_message(&*panic))),
    };
    let combined = match (operation_error, restore_error) {
        (Ok(()), None) => return,
        (Err(error), None) | (Ok(()), Some(error)) => error,
        (Err(error), Some(restore)) => format!("{error}; {restore}"),
    };
    record_failure(slot, combined);
}

impl Checkpointer {
    /// Opens the checkpoint connection on the Store at `path`, which the
    /// session's own connection has already opened in WAL mode, and starts
    /// its thread. Failure refuses the session's open: without it the log
    /// would never be copied while the session lives.
    ///
    /// `synchronous` is the session profile's value. A checkpoint copies log
    /// frames into the database file, so it must synchronize exactly as the
    /// session does: under NORMAL a pass at 0 would mark frames copied that
    /// never reached the disk, and the writer would restart the log over them.
    ///
    /// The connection starts with `checkpoint_fullfsync=0` and reads it back:
    /// a routine pass syncs the Store file with plain `fsync`, which on macOS
    /// does not flush the drive's cache (owner, 2026-11-23: F_FULLFSYNC on
    /// every pass pushed write-heavy suites past the 120 s test ceiling).
    /// Automatic idle PASSIVE and TRUNCATE passes temporarily set
    /// `checkpoint_fullfsync=1` and restore 0 before releasing any acquired
    /// writer lane and the pass guard, matching the explicit idle TRUNCATE and
    /// last close on the session's own connection. The
    /// remaining macOS window is in `docs/architecture/engine/store/sqlite.md`.
    /// Returns the initial read-back value.
    pub(crate) fn start(path: &Path, synchronous: i64) -> Result<(Self, i64), BackendError> {
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(rows::error)?;
        connection
            .busy_timeout(std::time::Duration::ZERO)
            .map_err(rows::error)?;
        connection
            .set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)
            .map_err(rows::error)?;
        let work = std::cell::RefCell::new(super::connection::SqlWork::default());
        for pragma in [
            format!("PRAGMA synchronous={synchronous}"),
            "PRAGMA fullfsync=0".to_owned(),
            "PRAGMA checkpoint_fullfsync=0".to_owned(),
            "PRAGMA wal_autocheckpoint=0".to_owned(),
        ] {
            query::run(&connection, &pragma, vec![], &work)?;
        }
        let applied = query::run(&connection, "PRAGMA synchronous", vec![], &work)?
            .first()
            .ok_or(BackendError::Integrity)?
            .get::<i64>(0)?;
        if applied != synchronous {
            return Err(BackendError::Integrity);
        }
        let checkpoint_fullfsync =
            query::run(&connection, "PRAGMA checkpoint_fullfsync", vec![], &work)?
                .first()
                .ok_or(BackendError::Integrity)?
                .get::<i64>(0)?;
        if checkpoint_fullfsync != 0 {
            return Err(BackendError::Integrity);
        }
        let mode = query::run(&connection, "PRAGMA journal_mode", vec![], &work)?
            .first()
            .ok_or(BackendError::Integrity)?
            .get::<String>(0)?;
        if mode != "wal" {
            return Err(BackendError::Integrity);
        }
        let page_size = query::run(&connection, "PRAGMA page_size", vec![], &work)?
            .first()
            .ok_or(BackendError::Integrity)?
            .get::<i64>(0)?;
        if page_size <= 0 {
            return Err(BackendError::Integrity);
        }
        let page_size = page_size as u64;
        let path = path.to_path_buf();
        let pass = Arc::new(Mutex::new(()));
        let quiet = Arc::new(AtomicBool::new(false));
        let failure = Arc::new(Mutex::new(None));
        let counted = Arc::new(Mutex::new(None::<CheckpointOutcome>));
        let (wake, woken) = mpsc::sync_channel::<()>(1);
        let held = pass.clone();
        let quietly = quiet.clone();
        let failed = failure.clone();
        let latest = counted.clone();
        let thread = std::thread::Builder::new()
            .name("layerfs-store-checkpoint".to_owned())
            .spawn(move || {
                let mut threshold = match injected!(log_threshold(&path), CheckpointThresholdError)
                {
                    Ok(threshold) => threshold,
                    Err(error) => {
                        record_failure(&failed, format!("threshold metadata: {error:?}"));
                        MAX_LOG_BYTES
                    }
                };
                let routine = |threshold: &mut u64| {
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                        || -> Result<(), String> {
                            let _pass = held.lock().unwrap_or_else(|e| e.into_inner());
                            // The counts the latest write read; none when no
                            // write since the last pass left any (a nested
                            // write, a failed probe). WAL length includes
                            // frames already copied and is not the work
                            // remaining.
                            let Some(probe) =
                                latest.lock().unwrap_or_else(|e| e.into_inner()).take()
                            else {
                                return Ok(());
                            };
                            let Some(uncopied) = probe
                                .uncopied_bytes(page_size)
                                .map_err(|error| format!("NOOP result: {error}"))?
                            else {
                                return Ok(());
                            };
                            if uncopied <= *threshold {
                                return Ok(());
                            }
                            #[cfg(feature = "store-fault")]
                            crate::backend::fault::hit(
                                crate::backend::fault::FaultPoint::CheckpointPass,
                            );
                            checkpoint_result(
                                "PASSIVE",
                                injected!(
                                    query::run(
                                        &connection,
                                        "PRAGMA wal_checkpoint(PASSIVE)",
                                        vec![],
                                        &work,
                                    ),
                                    CheckpointPassiveError
                                ),
                            )?;
                            // Frames left by expected contention stay valid
                            // for the next committed write's maintenance cycle.
                            *threshold = injected!(log_threshold(&path), CheckpointThresholdError)
                                .map_err(|error| format!("threshold metadata: {error:?}"))?;
                            Ok(())
                        },
                    ));
                    if outcome.is_err() {
                        held.clear_poison();
                    }
                    record_unwind_failure(&failed, "PASSIVE", outcome, None);
                };
                let idle = |threshold: &mut u64| {
                    let restore_error = RefCell::new(None);
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                        || -> Result<(), String> {
                            let _pass = held.lock().unwrap_or_else(|e| e.into_inner());
                            if quietly.load(Ordering::Acquire) {
                                return Ok(());
                            }
                            let bytes =
                                injected!(super::checkpoint::wal_bytes(&path), CheckpointWalError)
                                    .map_err(|error| format!("WAL metadata: {error:?}"))?;
                            if bytes == 0 {
                                return Ok(());
                            }
                            let mut restore = FullfsyncRestore {
                                connection: &connection,
                                work: &work,
                                error: &restore_error,
                                writer: None,
                            };
                            // The idle PASSIVE also uses F_FULLFSYNC on macOS:
                            // it may copy frames that a sub-threshold routine
                            // notification deliberately left in the log.
                            injected!(
                                query::run(
                                    &connection,
                                    "PRAGMA checkpoint_fullfsync=1",
                                    vec![],
                                    &work,
                                ),
                                CheckpointArmError
                            )
                            .map_err(|error| format!("checkpoint_fullfsync=1: {error:?}"))?;
                            // A holder of the lane may be writing the
                            // wal-index header this pass reads first; the
                            // re-read would take SQLite's write lock from the
                            // next write (#1414). The frames then stay in the
                            // log, not yet synced, until a later pass copies
                            // them: this thread makes one only after its
                            // session's next committed write.
                            // A free lane goes back at once: the copy and its
                            // sync never hold it.
                            match Writer::try_acquire(&path) {
                                Ok(Some(free)) => drop(free),
                                Ok(None) => return Ok(()),
                                Err(error) => return Err(format!("writer lane: {error:?}")),
                            }
                            // Copy before taking the directory lane, leaving
                            // TRUNCATE with no frame copy or file sync to do.
                            let passive = checkpoint_result(
                                "PASSIVE",
                                injected!(
                                    query::run(
                                        &connection,
                                        "PRAGMA wal_checkpoint(PASSIVE)",
                                        vec![],
                                        &work,
                                    ),
                                    CheckpointPassiveError
                                ),
                            )?;
                            *threshold = injected!(log_threshold(&path), CheckpointThresholdError)
                                .map_err(|error| format!("threshold metadata: {error:?}"))?;
                            if passive.busy != 0 {
                                return Ok(());
                            }
                            // TRUNCATE takes SQLite's WAL write lock. Only a
                            // held lane is expected; acquisition errors are recorded.
                            restore.writer =
                                match injected!(Writer::try_acquire(&path), CheckpointLaneError) {
                                    Ok(Some(writer)) => Some(writer),
                                    Ok(None) => return Ok(()),
                                    Err(error) => return Err(format!("writer lane: {error:?}")),
                                };
                            #[cfg(feature = "store-fault")]
                            crate::backend::fault::hit(
                                crate::backend::fault::FaultPoint::CheckpointIdle,
                            );
                            checkpoint_result(
                                "TRUNCATE",
                                injected!(
                                    query::run(
                                        &connection,
                                        "PRAGMA wal_checkpoint(TRUNCATE)",
                                        vec![],
                                        &work,
                                    ),
                                    CheckpointTruncateError
                                ),
                            )?;
                            *threshold = injected!(log_threshold(&path), CheckpointThresholdError)
                                .map_err(|error| format!("threshold metadata: {error:?}"))?;
                            Ok(())
                        },
                    ));
                    if outcome.is_err() {
                        held.clear_poison();
                    }
                    record_unwind_failure(
                        &failed,
                        "idle checkpoint",
                        outcome,
                        restore_error.into_inner(),
                    );
                };
                'session: loop {
                    if woken.recv().is_err() {
                        break;
                    }
                    routine(&mut threshold);
                    loop {
                        match woken.recv_timeout(IDLE_QUIET) {
                            Ok(()) => routine(&mut threshold),
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                idle(&mut threshold);
                                break;
                            }
                            Err(mpsc::RecvTimeoutError::Disconnected) => break 'session,
                        }
                    }
                }
                if quietly.load(Ordering::Acquire)
                    && connection
                        .set_db_config(
                            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
                            true,
                        )
                        .is_err()
                {
                    record_failure(&failed, "NO_CKPT_ON_CLOSE after quarantine".to_owned());
                    // As `State::drop`: retain it until process exit rather
                    // than tear the WAL down outside the lane.
                    std::mem::forget(connection);
                }
            })
            .map_err(|_| BackendError::Unknown)?;
        Ok((
            Self {
                pass,
                quiet,
                failure,
                counted,
                wake: Some(wake),
                thread: Some(thread),
            },
            checkpoint_fullfsync,
        ))
    }

    /// Latest unexpected SQL, metadata, panic or channel failure observed
    /// from the checkpoint thread. Expected contention is not recorded.
    pub(crate) fn last_failure(&self) -> Option<String> {
        self.failure
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Makes this connection's eventual close skip SQLite's checkpoint and
    /// sidecar removal (finding #2): see `State::close_quarantined`.
    pub(crate) fn close_quietly(&self) {
        self.quiet.store(true, Ordering::Release);
    }

    /// After a write commits: keeps the counts its [`probe`] read, or records
    /// the probe's failure, and notifies the thread. One queued notification
    /// covers intervening commits, whose latest counts the thread reads;
    /// receiving it starts a quiet period no earlier than any notification
    /// coalesced behind it.
    pub(crate) fn committed(&self, probe: Option<Result<CheckpointOutcome, String>>) {
        match probe {
            Some(Ok(counts)) => {
                *self.counted.lock().unwrap_or_else(|e| e.into_inner()) = Some(counts);
            }
            Some(Err(error)) => record_failure(&self.failure, error),
            None => {}
        }
        if let Some(wake) = &self.wake {
            if let Err(mpsc::TrySendError::Disconnected(())) = wake.try_send(()) {
                record_failure(
                    &self.failure,
                    "SQLite WAL checkpoint thread disconnected".to_owned(),
                );
            }
        }
    }

    /// Waits for a pass running now and keeps the next one from starting
    /// while the guard lives: an explicit idle checkpoint is not left `Busy`
    /// by this thread.
    pub(crate) fn hold(&self) -> MutexGuard<'_, ()> {
        self.pass.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Drop for Checkpointer {
    /// Ends the thread after its current pass and closes its connection,
    /// before the session's own connection closes.
    /// This connection is SQLite's last one only after a quarantined State
    /// closed the main connection, and that close set `quiet`, so this close
    /// then neither checkpoints nor removes the WAL and SHM files. Do not
    /// reacquire the directory lane here; a quarantined State may still
    /// retain it while this join completes.
    fn drop(&mut self) {
        self.wake.take();
        if let Some(thread) = self.thread.take() {
            if thread.join().is_err() {
                record_failure(
                    &self.failure,
                    "SQLite WAL checkpoint thread panicked outside a pass".to_owned(),
                );
            }
        }
    }
}
