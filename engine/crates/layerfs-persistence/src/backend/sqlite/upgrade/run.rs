//! `store upgrade` on a SQLite Store (#804 §5.1): one raw connection with
//! the Normal profile's settings, exclusive file access, the Writer lane
//! taken once, and the whole chain in one `BEGIN IMMEDIATE` transaction
//! checked before COMMIT. A cancel interrupts the running statement until
//! `commit` starts; anything after COMMIT that fails is a warning.
use super::format::{classify, read_header, refusal, with_suffix, Header};
use super::step::{error, Chain, Context, Shipped};
use super::verify;
use crate::backend::sqlite::lane::lifetime::{Lifetime, LifetimeError};
use crate::backend::sqlite::lane::writer_admission::Writer;
use crate::backend::sqlite::lifecycle::identity::FileIdentity;
use crate::upgrade::{
    run as run_chain, FormatEvidence, UpgradeError, UpgradeOutcome, UpgradeReport, UpgradeRequest,
    UpgradeWork, SQLITE_LATEST,
};
use crate::{PersistenceConfig, SqliteHandles, SqlitePersistenceProfile};
use rusqlite::{Connection, OpenFlags};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

// POSIX releases a process's fcntl locks on *any* close of that inode.
// Keep raw header readers out of this process's exclusive SQLite upgrade,
// including through aliases. Other Stores and parallel readers stay independent.
// No filesystem or database work runs under this mutex.
struct Access(Option<FileIdentity>, bool);

static ACTIVE: Mutex<Vec<(Option<FileIdentity>, bool)>> = Mutex::new(Vec::new());

impl Access {
    fn enter(path: &Path, exclusive: bool) -> Result<Self, UpgradeError> {
        let file = FileIdentity::capture(path)
            .map_err(|e| UpgradeError::Failed(format!("reading {}: {e}", path.display())))?;
        let mut active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
        if active.iter().any(|a| a.0 == file && (exclusive || a.1)) {
            return Err(UpgradeError::Busy("Store format is in use".to_owned()));
        }
        active.push((file, exclusive));
        Ok(Self(file, exclusive))
    }
}

impl Drop for Access {
    fn drop(&mut self) {
        let mut active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(index) = active.iter().position(|a| *a == (self.0, self.1)) {
            active.swap_remove(index);
        }
    }
}

/// [`crate::upgrade::sqlite_format_evidence`].
pub(crate) fn evidence(path: &Path) -> Result<FormatEvidence, UpgradeError> {
    evidence_through::<Shipped>(path)
}

/// [`evidence`] as `C`'s steps read the Store.
pub(crate) fn evidence_through<C: Chain>(path: &Path) -> Result<FormatEvidence, UpgradeError> {
    let _access = Access::enter(path, false)?;
    let (application_id, user_version) = read_header(path)?;
    let header = classify(application_id, user_version);
    let variant = match header {
        Header::Schema(schema) => recorded_variant::<C>(path, schema, user_version),
        _ => None,
    };
    Ok(FormatEvidence {
        format: super::format::format(header, C::FLOOR),
        raw: user_version,
        variant,
    })
}

/// The recorded-source variant of a Store of format `schema`, as the step
/// from it would recognize it; none without one. When the WAL holds no
/// committed frame the main file is the whole state and is read on an
/// immutable connection (no lock, no sidecar); otherwise on a plain
/// read-only connection, which sees the WAL. Evidence only: an unreadable
/// Store is no variant.
fn recorded_variant<C: Chain>(path: &Path, schema: i64, user_version: i64) -> Option<String> {
    // Store S on a fresh description: contention returns `None` (`variant: null`
    // in the doctor's evidence, not an `Err`/`{error}` map or `unknown` format).
    let Ok(_store_s) = Lifetime::existing_store_shared(path) else {
        return None;
    };
    let recognize = (C::steps().iter().find(|step| step.from == schema))?.recognize;
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI;
    let connection = match super::format::wal_committed(path).ok()? {
        false => {
            let uri = crate::backend::sqlite::compact::verify::immutable_uri(path);
            Connection::open_with_flags(uri, flags).ok()?
        }
        true => Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?,
    };
    connection.busy_timeout(Duration::ZERO).ok()?;
    connection.execute_batch("BEGIN").ok()?;
    let cancel = AtomicBool::new(false);
    let mut context = Context::new(&connection, user_version, None, &cancel);
    recognize(&mut context).ok()?.map(str::to_owned)
}

/// The raw connection: read-write, no mutex, DEFENSIVE off (the step
/// rewrites `sqlite_schema`), no busy wait, then the Normal profile's
/// settings and the exclusive locking mode before the first read.
fn open(path: &Path) -> Result<Connection, UpgradeError> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let connection = Connection::open_with_flags(path, flags)
        .map_err(|e| UpgradeError::Failed(format!("opening {}: {e}", path.display())))?;
    connection
        .set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_DEFENSIVE, false)
        .map_err(|e| error(e, "DEFENSIVE off"))?;
    connection
        .busy_timeout(Duration::ZERO)
        .map_err(|e| error(e, "busy_timeout"))?;
    connection
        .execute_batch("PRAGMA locking_mode=EXCLUSIVE")
        .map_err(|e| error(e, "locking_mode"))?;
    Ok(connection)
}

/// The first statements after `locking_mode=EXCLUSIVE`: preparing them
/// reads the schema, which takes the exclusive file lock; a SHARED lock any
/// other open connection holds refuses it (`InUse`). Returns the header's
/// `application_id`.
fn first_read(connection: &Connection) -> Result<i64, UpgradeError> {
    let busy = |e: rusqlite::Error, what: &str| match e.sqlite_error_code() {
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
            UpgradeError::InUse("another connection has the Store file open".to_owned())
        }
        _ => error(e, what),
    };
    connection
        .execute_batch(
            "PRAGMA synchronous=NORMAL; PRAGMA checkpoint_fullfsync=1; PRAGMA wal_autocheckpoint=0",
        )
        .map_err(|e| busy(e, "connection settings"))?;
    connection
        .query_row("PRAGMA application_id", [], |r| r.get(0))
        .map_err(|e| busy(e, "reading the header"))
}

/// [`crate::upgrade::upgrade_sqlite`].
pub(crate) fn upgrade(
    path: &Path,
    expected_binding: Option<&[u8]>,
    request: &UpgradeRequest<'_>,
    phase: &mut dyn FnMut(&'static str),
) -> Result<UpgradeReport, UpgradeError> {
    upgrade_through::<Shipped>(path, expected_binding, request, phase)
}

/// [`upgrade`] through `C`'s steps.
pub(crate) fn upgrade_through<C: Chain>(
    path: &Path,
    expected_binding: Option<&[u8]>,
    request: &UpgradeRequest<'_>,
    phase: &mut dyn FnMut(&'static str),
) -> Result<UpgradeReport, UpgradeError> {
    if request.cancel.load(Ordering::Acquire) {
        phase("check");
        return Err(UpgradeError::Stopped);
    }
    // Store X first, before `Access`, sidecar inspection or any SQLite open.
    // Held to the end of this function; confirmation opens borrow it.
    let store_x = Lifetime::store_exclusive(path).map_err(|error| match error {
        LifetimeError::Busy => {
            UpgradeError::InUse("another connection has the Store file open".into())
        }
        LifetimeError::Unsupported(why) => UpgradeError::Unsupported(why.to_owned()),
        LifetimeError::Conflict(why) => UpgradeError::Busy(why.to_owned()),
        LifetimeError::Io(error) => UpgradeError::Failed(format!("the Store lock: {error}")),
    })?;
    Lifetime::reclaim_scoped(path).map_err(|error| UpgradeError::Failed(format!("{error}")))?;
    let _access = Access::enter(path, true)?;
    // The exclusive connection keeps its WAL index in heap memory and never
    // opens a `-shm`; one already here (a read-only session cannot remove
    // its sidecars when it closes) is not left by this run.
    let shm_before = with_suffix(path, "-shm").exists();
    let connection = open(path)?;
    let application_id = first_read(&connection)?;
    let lane = match Writer::try_acquire(path) {
        Ok(Some(lane)) => lane,
        Ok(None) => {
            drop(connection);
            return Err(UpgradeError::Busy(
                "the Store's Writer lane is held".to_owned(),
            ));
        }
        Err(e) => return Err(UpgradeError::Failed(format!("the Writer lane: {e:?}"))),
    };
    struct Cleanup {
        connection: Option<Connection>,
        lane: Option<Writer>,
    }
    impl Cleanup {
        fn take(mut self) -> (Connection, Writer) {
            (
                self.connection.take().expect("open connection"),
                self.lane.take().expect("acquired lane"),
            )
        }
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            if let Some(connection) = self.connection.take() {
                let _ = connection.execute_batch("ROLLBACK");
                let _ = connection.close();
            }
            if let Some(lane) = self.lane.take() {
                let _ = lane.release();
            }
        }
    }
    let cleanup = Cleanup {
        connection: Some(connection),
        lane: Some(lane),
    };
    // `stopped` is held around every `interrupt()`: once the commit path
    // has set it (under the lock) no interrupt can be in flight or follow,
    // and one issued earlier, between statements, is cleared by SQLite when
    // the next statement starts with none active, so COMMIT cannot be
    // interrupted.
    let stopped = Mutex::new(false);
    let interrupt = cleanup
        .connection
        .as_ref()
        .expect("open connection")
        .get_interrupt_handle();
    let outcome = std::thread::scope(|scope| {
        struct Stop<'a>(&'a Mutex<bool>);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                *self.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
            }
        }
        // admitted before the transaction: without the watcher no cancel
        // could cut the conversion, so one the OS refuses starts none
        let watcher = std::thread::Builder::new()
            .name("layerfs-sql-upgrade-watch".into())
            .spawn_scoped(scope, || loop {
                {
                    let stopped = stopped.lock().unwrap_or_else(|e| e.into_inner());
                    if *stopped {
                        return;
                    }
                    if request.cancel.load(Ordering::SeqCst) {
                        interrupt.interrupt();
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            })
            .map_err(|error| {
                UpgradeError::Failed(format!(
                    "the upgrade's cancel watcher did not start ({error}); the Store was not changed"
                ))
            })?;
        let stop = Stop(&stopped);
        let stop_watcher = || {
            *stopped.lock().unwrap_or_else(|e| e.into_inner()) = true;
        };
        #[cfg(feature = "store-fault")]
        crate::backend::fault::hit(crate::backend::fault::FaultPoint::SqliteUpgrade);
        let result = transaction::<C>(
            cleanup.connection.as_ref().expect("open connection"),
            application_id,
            expected_binding,
            request,
            phase,
            stop_watcher,
        );
        drop(stop);
        let _ = watcher.join();
        result
    });
    let (connection, lane) = cleanup.take();
    match outcome {
        Ok(Done::Current(user_version)) => {
            let _ = connection.close();
            let _ = lane.release();
            Ok(report(
                UpgradeOutcome::Current,
                user_version,
                user_version,
                Vec::new(),
                0,
                Vec::new(),
            ))
        }
        Ok(Done::Committed {
            before,
            after,
            steps,
            binding,
            settled,
        }) => {
            let mut warnings = Vec::new();
            if settled > 0 {
                warnings.push(format!(
                    "settled {settled} provably dead {}",
                    verify::intent_rows(settled)
                ));
            }
            match connection.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                r.get::<_, i64>(0)
            }) {
                Ok(0) => {}
                Ok(_) => warnings.push("the WAL checkpoint after COMMIT was busy".to_owned()),
                Err(e) => warnings.push(format!("the WAL checkpoint after COMMIT failed: {e}")),
            }
            if let Err((_, e)) = connection.close() {
                warnings.push(format!("closing after COMMIT failed: {e}"));
            }
            if lane.release().is_err() {
                warnings.push("releasing the Writer lane failed".to_owned());
            }
            for (suffix, before) in [("-wal", false), ("-shm", shm_before)] {
                if !before && with_suffix(path, suffix).exists() {
                    warnings.push(format!("a {suffix} file is left beside the Store"));
                }
            }
            confirm(path, &binding, &mut warnings, &store_x);
            Ok(report(
                UpgradeOutcome::Upgraded,
                before,
                after,
                steps,
                1,
                warnings,
            ))
        }
        Err(failure) => {
            // Never reuse a connection after a `writable_schema` change: roll
            // back and close it, then release the lane.
            let _ = connection.execute_batch("ROLLBACK");
            let _ = connection.close();
            let _ = lane.release();
            Err(failure)
        }
    }
}

enum Done {
    Current(i64),
    Committed {
        before: i64,
        after: i64,
        steps: Vec<String>,
        binding: Vec<u8>,
        settled: usize,
    },
}

/// `check`, `convert`, `verify` and the COMMIT, on the open connection.
fn transaction<C: Chain>(
    connection: &Connection,
    application_id: i64,
    expected_binding: Option<&[u8]>,
    request: &UpgradeRequest<'_>,
    phase: &mut dyn FnMut(&'static str),
    stop_watcher: impl FnOnce(),
) -> Result<Done, UpgradeError> {
    phase("check");
    let mut context = Context::new(connection, 0, request.failpoint, request.cancel);
    context.exec("BEGIN IMMEDIATE")?;
    let user_version: i64 = connection
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(|e| error(e, "reading user_version"))?;
    let header = classify(application_id, user_version);
    if let Some(refused) = refusal(header, user_version, C::FLOOR) {
        return Err(refused);
    }
    // A delayed worker request can reach a replacement at the same path.
    // Check on this connection before even settling abandoned intents.
    let current = header == Header::Schema(SQLITE_LATEST);
    let binding: Vec<u8> = if current && expected_binding.is_none() {
        Vec::new()
    } else {
        connection
            .query_row("SELECT binding_key FROM history_meta WHERE id=1", [], |r| {
                r.get(0)
            })
            .map_err(|e| error(e, "reading the binding"))?
    };
    if expected_binding.is_some_and(|expected| expected != binding.as_slice()) {
        return Err(UpgradeError::Busy(
            "the Store was replaced before the upgrade".to_owned(),
        ));
    }
    if current {
        connection
            .execute_batch("ROLLBACK")
            .map_err(|e| error(e, "ROLLBACK"))?;
        return Ok(Done::Current(SQLITE_LATEST));
    }
    context.user_version = user_version;
    let format_before = match header {
        Header::Schema(schema) => schema,
        _ => C::FLOOR,
    };
    let settled = verify::settle_dead_intents(connection)?;
    let before = verify::values(connection)?;
    let rows_before = verify::rows(connection)?;
    #[cfg(feature = "store-fault")]
    crate::backend::fault::stage("store.upgrade:AfterCheck", &|| {
        request.cancel.load(Ordering::SeqCst)
    });
    context.cancelled()?;

    phase("convert");
    let names = run_chain(&mut context, &C::steps(), format_before, SQLITE_LATEST)?;
    let expected =
        C::rows_after(&rows_before, user_version, context.user_version).ok_or_else(|| {
            UpgradeError::Failed("verify: no frozen target for the live schema".to_owned())
        })?;
    #[cfg(feature = "store-fault")]
    crate::backend::fault::stage("store.upgrade:AfterConvert", &|| {
        request.cancel.load(Ordering::SeqCst)
    });

    phase("verify");
    context.cancelled()?;
    verify::verify(connection, &before, &expected, context.user_version)?;
    context.cancelled()?;
    #[cfg(feature = "store-fault")]
    crate::backend::fault::stage("store.upgrade:AfterVerify", &|| {
        request.cancel.load(Ordering::SeqCst)
    });

    // The point of no return: the watcher stops before COMMIT and cancel is
    // not read again.
    stop_watcher();
    phase("commit");
    if let Err(failure) = context.exec_past_cancel("COMMIT") {
        return Err(match failure {
            // A test stop after the COMMIT: the transaction is committed.
            UpgradeError::Failed(text) if text.starts_with("failpoint") => {
                UpgradeError::Unknown(text)
            }
            // SQLite keeps the transaction open after a COMMIT it refused
            // (autocommit still off): provably not committed, and the
            // failure path rolls it back.
            other if !connection.is_autocommit() => UpgradeError::Failed(format!(
                "COMMIT was refused with the transaction still open, rolled back: {other:?}"
            )),
            other => UpgradeError::Unknown(format!("COMMIT: {other:?}")),
        });
    }
    #[cfg(feature = "store-fault")]
    crate::backend::fault::stage("store.upgrade:AfterCommit", &|| {
        request.cancel.load(Ordering::SeqCst)
    });
    Ok(Done::Committed {
        before: format_before,
        after: SQLITE_LATEST,
        steps: names,
        binding,
        settled,
    })
}

/// The cursor key of the confirming opens: they read nothing a cursor
/// signs, but an open refuses the all-zero key.
const CONFIRM_CURSOR_KEY: [u8; 32] = [0x5a; 32];

/// After COMMIT: the current build's read-only and diagnostic opens
/// accept the Store; a refusal is a warning (§6).
fn confirm(path: &Path, binding: &[u8], warnings: &mut Vec<String>, store_x: &Arc<Lifetime>) {
    let config = PersistenceConfig::sqlite(path.to_path_buf())
        .with_sqlite_profile(SqlitePersistenceProfile::Normal);
    for diagnostic in [false, true] {
        if let Err(e) = SqliteHandles::open_borrowed(
            config.clone(),
            binding,
            CONFIRM_CURSOR_KEY,
            false,
            diagnostic,
            Some(store_x.clone()),
        ) {
            let kind = if diagnostic {
                "diagnostic"
            } else {
                "read-only"
            };
            warnings.push(format!("the {kind} open after COMMIT failed: {e:?}"));
        }
    }
}

fn report(
    outcome: UpgradeOutcome,
    format_before: i64,
    format_after: i64,
    steps: Vec<String>,
    write_transactions: u32,
    warnings: Vec<String>,
) -> UpgradeReport {
    UpgradeReport {
        outcome,
        engine: "sqlite",
        format_before,
        format_after,
        steps,
        warnings,
        work: UpgradeWork {
            connects: 0,
            round_trips: 0,
            write_transactions,
        },
    }
}
