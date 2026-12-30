//! A SQLite chain (#804 §4, §5.1 step 4): its steps, the open transaction
//! they work on, and the schema rows they must leave.
//!
//! This release ships no SQLite step ([`Shipped`]): it writes the format
//! LayerFS 2.0.0 wrote, and [`crate::OLD_STORE_UPGRADER`] converts an older
//! one. The next format change adds its step here; until then the tests run
//! the upgrade with a small step of their own.
use super::frozen::Row;
use crate::upgrade::{Step, UpgradeError, SQLITE_LATEST};
use rusqlite::Connection;
use std::sync::atomic::{AtomicBool, Ordering};

/// Env naming the Unix socket a reached failpoint reports to before it
/// blocks until the harness kills the process (as compaction's gate).
#[cfg(unix)]
pub(crate) const CRASH_GATE_ENV: &str = "LAYERFS_UPGRADE_CRASH_GATE";

/// The open transaction every step works on.
pub struct Context<'c> {
    /// The connection the transaction is open on.
    pub connection: &'c Connection,
    /// The `user_version` the transaction holds now; a step's `apply` moves
    /// it on with the `PRAGMA`.
    pub user_version: i64,
    statements: u32,
    failpoint: Option<u32>,
    cancel: &'c AtomicBool,
}

impl<'c> Context<'c> {
    pub(crate) fn new(
        connection: &'c Connection,
        user_version: i64,
        failpoint: Option<u32>,
        cancel: &'c AtomicBool,
    ) -> Self {
        Self {
            connection,
            user_version,
            statements: 0,
            failpoint,
            cancel,
        }
    }

    /// Runs one writing statement, counted for the failpoint; refused
    /// `Stopped` before it starts once a stop is asked. Returns the
    /// rows it changed.
    pub fn exec(&mut self, sql: &str) -> Result<u64, UpgradeError> {
        self.cancelled()?;
        self.exec_past_cancel(sql)
    }

    /// [`Self::exec`] without the cancel check: the `COMMIT`, once the
    /// `commit` phase has started and cancel is no longer read.
    pub(crate) fn exec_past_cancel(&mut self, sql: &str) -> Result<u64, UpgradeError> {
        self.connection
            .execute_batch(sql)
            .map_err(|e| error(e, sql))?;
        self.statements += 1;
        if self.failpoint == Some(self.statements) {
            return Err(stop(self.statements));
        }
        Ok(self.connection.changes())
    }

    /// `Stopped` once a stop is asked.
    pub(crate) fn cancelled(&self) -> Result<(), UpgradeError> {
        match self.cancel.load(Ordering::SeqCst) {
            true => Err(UpgradeError::Stopped),
            false => Ok(()),
        }
    }
}

/// A rusqlite failure in words; an interrupted statement is a stop.
pub(crate) fn error(e: rusqlite::Error, what: &str) -> UpgradeError {
    match e.sqlite_error_code() {
        Some(rusqlite::ErrorCode::OperationInterrupted) => UpgradeError::Stopped,
        _ => UpgradeError::Failed(format!("{what}: {e}")),
    }
}

/// A reached test failpoint: with [`CRASH_GATE_ENV`] set it reports on that
/// socket with one line and blocks until the harness kills the process;
/// without it the run fails here and rolls back (the caller's failure path).
pub(crate) fn stop(statement: u32) -> UpgradeError {
    #[cfg(unix)]
    if let Some(gate) = std::env::var_os(CRASH_GATE_ENV) {
        use std::io::{Read, Write};
        if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(gate) {
            let _ = stream.write_all(b"R\n");
            let _ = stream.flush();
            // Never released: the harness SIGKILLs this process here.
            let mut release = [0u8; 1];
            let _ = stream.read(&mut release);
        }
    }
    UpgradeError::Failed(format!("failpoint {statement}"))
}

/// The steps a run takes a Store through, and the oldest format they take.
pub trait Chain {
    /// The oldest format with a step path to the latest.
    const FLOOR: i64;
    /// The steps, oldest first (rule 2).
    fn steps<'c>() -> Vec<Step<Context<'c>>>;
    /// The exact schema rows the steps from `user_version` `old` to `new`
    /// leave, from the exact rows before; `None` when they are not rows the
    /// steps take.
    fn rows_after(before: &[Row], old: i64, new: i64) -> Option<Vec<Row>>;
}

/// The chain `store upgrade` runs: no step, so its floor is the latest
/// format.
pub(crate) struct Shipped;

impl Chain for Shipped {
    const FLOOR: i64 = SQLITE_LATEST;
    fn steps<'c>() -> Vec<Step<Context<'c>>> {
        Vec::new()
    }
    fn rows_after(before: &[Row], old: i64, new: i64) -> Option<Vec<Row>> {
        (old == new).then(|| before.to_vec())
    }
}
