//! One exclusive owner connection for one disposable Workspace file.
use crate::{
    metrics, sql, DatabaseProfile, DatabaseWork, OverlayError, OverlayResult, ProfileConfig,
    StatementKind,
};
use rusqlite::{Connection, ToSql};
use std::{
    cell::{Cell, RefCell},
    ops::ControlFlow,
    path::Path,
    sync::Arc,
};

/// Daemon-local engine of one Workspace. The daemon runs short jobs on it one
/// at a time, each on its calling thread under the Workspace lock.
pub struct Overlay {
    #[cfg(windows)]
    pub(super) recovery: RefCell<Option<super::windows::Recovery>>,
    pub(crate) identity: u64,
    pub(crate) connection: Connection,
    pub(crate) open: RefCell<crate::open::OpenState>,
    pub(crate) work: RefCell<DatabaseWork>,
    /// Whether statements record more than their plain counts (`measure`).
    pub(crate) measured: Cell<bool>,
    pub(crate) payload_work: Cell<crate::PayloadWork>,
    pub(crate) quarantined: Cell<bool>,
    /// Connection-local readiness hints, never namespace/owner data. False is
    /// established only by an exact empty ready query; enqueue/release marks
    /// possible work. A rolled-back enqueue can leave only a false positive.
    pub(crate) maintenance_ready: Cell<bool>,
    /// Runtime state of the one bound Workspace. Atomic jobs snapshot this fixed
    /// value; known rollback restores it and unknown outcomes retain custody.
    pub(crate) workspace: Cell<Option<crate::WorkspaceState>>,
    /// Whether any namespace of this engine holds an orphan. Set when one
    /// is inserted, cleared by the job deleting the last one, and restored
    /// when a job fails, so it is exact:
    /// while false no orphan row and no orphan-domain inode row exists.
    pub(crate) orphan_seen: Cell<bool>,
    /// Whether this engine has ever written a reference piece. Set before
    /// the only statement that inserts one and restored when a job fails, so
    /// while it is false no piece row exists and no path issues a piece
    /// statement. It is never cleared.
    pub(crate) pieces_seen: Cell<bool>,
    /// The serials, directories and names that may have inode and name rows,
    /// marked before each row is inserted: a read of any other issues no SQL.
    pub(crate) touched: RefCell<crate::namespace::touched::Touched>,
    /// Copies of the last few inode and name rows of the current view: a read
    /// of one of them issues no SQL. A failed job empties it.
    pub(crate) recent: RefCell<crate::namespace::recent::RecentRows>,
    /// Whether the running atomic job may still finish one orphan's release
    /// itself. Set when a job starts, cleared by the first last reference
    /// that uses it and by every maintenance step, so one job does at most
    /// one maintenance step's rows of inline reclamation.
    pub(crate) release_step: Cell<bool>,
    /// What the running atomic job has asked of this connection.
    pub(super) transaction: Cell<Transaction>,
    /// The inode row write the running atomic job decided last and has not
    /// executed (`put_inode_row`).
    pub(super) last: RefCell<Option<InodeRow>>,
    /// Reply tickets of this engine's publications, shared with the threads
    /// that attempt replies.
    pub(crate) tickets: Arc<crate::ReplyTickets>,
    /// Tickets issued by the running atomic job, withdrawn if it fails.
    pub(crate) issued: RefCell<Vec<i64>>,
    pub(super) profile: DatabaseProfile,
    pub(super) allocation: crate::backing::physical::Allocation,
}
/// An atomic job starts its SQLite transaction at its first writing statement.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Transaction {
    None,
    /// The job has executed no writing statement; its reads ran in autocommit.
    Wanted,
    /// BEGIN is executing for the job's first writing statement.
    Beginning,
    Begun,
    /// The job's only writing statement executes at its end, in autocommit:
    /// SQLite begins and commits one transaction around it and rolls it back
    /// itself if it fails.
    Alone,
}
/// The statement that writes one inode row, and the values of the row it
/// takes, as places in [`InodeRow::values`].
type RowWrite = (&'static str, &'static [usize]);
/// One decided write of an inode row. The values are in the order of the
/// parameters of `INODE_INSERT`.
pub(crate) struct InodeRow {
    pub values: [i64; 15],
    pub write: RowWrite,
}
impl InodeRow {
    const ALL: &'static [usize] = &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14];
    pub const INSERT: RowWrite = (sql::INODE_INSERT, Self::ALL);
    pub const UPDATE: RowWrite = (sql::INODE_UPDATE, Self::ALL);
    pub const FILE: RowWrite = (sql::INODE_UPDATE_FILE, &[0, 1, 3, 4, 5, 6, 7, 14]);
    pub const DIRECTORY: RowWrite = (sql::INODE_UPDATE_DIRECTORY, &[0, 1, 4, 5, 10, 11, 14]);
}
impl Overlay {
    /// Creates fresh disposable state once. An existing path is refused.
    /// Failed startup leaves its created artifact in custody; no implicit replay.
    pub fn create(path: &Path, config: ProfileConfig) -> OverlayResult<Self> {
        Self::create_observed(path, config).result
    }

    /// Creates one engine while retaining startup work on success or failure.
    pub fn create_observed(path: &Path, config: ProfileConfig) -> crate::Creation {
        crate::backing::startup::create(path, config)
    }
    /// Copies a closed empty template into a fresh owned file and opens it.
    /// Schema DDL is paid by template creation; settings and identities are
    /// verified on each connection. A failed copy/open retains its artifact.
    pub fn copy_template_observed(
        path: &Path,
        config: ProfileConfig,
        template: &Path,
    ) -> crate::Creation {
        crate::backing::startup::copy_template(path, config, template)
    }

    /// Checked close of the sole disposable connection. It performs no sync.
    /// Callers establish all request/capture/handle fences before consuming it.
    /// The path is retained on failure; close never authorizes an implicit replay.
    pub fn close_database(self) -> OverlayResult<()> {
        self.close_database_file().map(drop)
    }
    /// Checked close retaining only the physical file identity, for an immutable
    /// template observed after readiness. The returned handle has no connection.
    pub fn close_database_file(self) -> OverlayResult<crate::ClosedFile> {
        self.connection.flush_prepared_statement_cache();
        let open = self.open.into_inner();
        self.connection
            .close()
            .map_err(|refused| OverlayError::Uncertain {
                cause: Box::new(OverlayError::Close(Box::new(crate::CloseFailure::retain(
                    refused, open,
                )))),
                completion: None,
            })?;
        Ok(crate::ClosedFile {
            allocation: self.allocation,
        })
    }

    /// Selected settings actually read back from this initialized connection.
    pub fn profile(&self) -> &DatabaseProfile {
        &self.profile
    }
    /// Bounded cumulative statement-family observations, not phase-local
    /// memory: what ran since the engine was created or its owner last took
    /// them (`take_work`).
    pub fn diagnostics(&self) -> DatabaseWork {
        *self.work.borrow()
    }
    /// Moves the statement observations to `sql`, so an owner adds what each
    /// of its jobs ran to its own totals without a copy of the counters.
    pub fn take_work(&self, sql: &mut DatabaseWork) {
        self.work.borrow_mut().move_to(sql);
    }
    /// Whether the statements that follow also record their time, SQLite's
    /// step counters and the size of the values they return. A new engine
    /// does; an owner decides it for each of its jobs.
    pub fn measure(&self, on: bool) {
        self.measured.set(on);
    }
    /// Whether any inode or name row may exist. A known whole-job rollback
    /// restores the answer of an overlay that had none.
    pub fn overlay_write_seen(&self) -> bool {
        !self.touched.borrow().none()
    }
    /// Whether an uncertain outcome closed this engine to every later job and
    /// maintenance step. It is never cleared.
    pub fn quarantined(&self) -> bool {
        self.quarantined.get()
    }
    /// Whether a maintenance turn may find work: the connection-local hints
    /// that live `maintain` consults. False is exact; true can
    /// be a false positive that the next turn clears. Releases that still
    /// wait for others are no reason for a turn (`releases_waiting`).
    pub fn maintenance_pending(&self) -> bool {
        self.maintenance_ready.get()
    }
    /// Codec/composed-window copies from the same exclusive owner scope.
    pub fn payload_work(&self) -> crate::PayloadWork {
        self.payload_work.get()
    }
    /// Physical page-count and freelist observations; not exclusive Workspace bytes.
    pub fn pages(&self) -> OverlayResult<(u64, u64)> {
        self.available()?;
        // Pagecount expires its own VM. Prepare it once for this observation
        // rather than caching an expired statement and automatically repreparing.
        let pages = self.query_using(
            StatementKind::Startup,
            "PRAGMA main.page_count",
            &[],
            0,
            (false, usize::MAX),
            |r| unsigned(r, 0),
        )?[0];
        let free = self.query(
            StatementKind::Startup,
            "PRAGMA main.freelist_count",
            &[],
            0,
            |r| unsigned(r, 0),
        )?[0];
        Ok((pages, free))
    }
    pub(crate) fn available(&self) -> OverlayResult<()> {
        if self.quarantined.get() {
            Err(OverlayError::Quarantined)
        } else {
            Ok(())
        }
    }
    /// Nonrecycled identity for exact typed token validation, not routing.
    pub const fn engine(&self) -> u64 {
        self.identity
    }
    pub(crate) fn query<T>(
        &self,
        kind: StatementKind,
        sql: &str,
        params: &[&dyn ToSql],
        bytes: u64,
        mut decode: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    ) -> OverlayResult<Vec<T>> {
        self.query_until(kind, sql, params, bytes, |row| {
            decode(row).map(ControlFlow::Continue)
        })
    }
    /// [`Self::query`] whose `decode` may break with the last row it wants.
    pub(crate) fn query_until<T>(
        &self,
        kind: StatementKind,
        sql: &str,
        params: &[&dyn ToSql],
        bytes: u64,
        decode: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<ControlFlow<T, T>>,
    ) -> OverlayResult<Vec<T>> {
        self.query_using_until(kind, sql, params, bytes, (true, usize::MAX), decode)
    }
    /// The same statement stopped after its first `rows` rows, for a window
    /// whose size its caller chooses. A bound `LIMIT` would prepare the
    /// statement again whenever the bound changes.
    pub(crate) fn query_rows<T>(
        &self,
        (kind, sql): (StatementKind, &str),
        params: &[&dyn ToSql],
        bytes: u64,
        rows: usize,
        decode: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    ) -> OverlayResult<Vec<T>> {
        self.query_using(kind, sql, params, bytes, (true, rows), decode)
    }
    fn query_using<T>(
        &self,
        kind: StatementKind,
        sql: &str,
        params: &[&dyn ToSql],
        bytes: u64,
        (cached, rows): (bool, usize),
        mut decode: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    ) -> OverlayResult<Vec<T>> {
        self.query_using_until(kind, sql, params, bytes, (cached, rows), |row| {
            decode(row).map(ControlFlow::Continue)
        })
    }
    fn query_using_until<T>(
        &self,
        kind: StatementKind,
        sql: &str,
        params: &[&dyn ToSql],
        bytes: u64,
        (cached, rows): (bool, usize),
        decode: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<ControlFlow<T, T>>,
    ) -> OverlayResult<Vec<T>> {
        self.available()?;
        self.settle_last()?;
        let wanted = matches!(self.transaction.get(), Transaction::Wanted);
        let writing = || {
            if wanted {
                self.begin()
            } else {
                Ok(())
            }
        };
        let result = metrics::query_until(
            &self.connection,
            &self.work,
            kind,
            metrics::Query {
                sql,
                params,
                bound_bytes: bytes,
                cached,
                rows,
                measured: self.measured.get(),
                before_write: Some(&writing),
            },
            decode,
        );
        result.map_err(|cause| self.failed(cause))
    }

    /// One writing statement, with its original counted outcome.
    pub(crate) fn execute(
        &self,
        kind: StatementKind,
        sql: &str,
        params: &[&dyn ToSql],
        bytes: u64,
    ) -> OverlayResult<u64> {
        self.query(kind, sql, params, bytes, |_| Ok(()))?;
        Ok(self.connection.changes())
    }
    /// Writes one inode row inside the running atomic job. It is executed
    /// before the job's next statement or in-place write, or at the end of
    /// the job. A job that wrote nothing else is then one statement and needs
    /// no BEGIN and COMMIT around it. A row that is not there to update, or is
    /// there already, fails the job like any other statement of it. Such a job
    /// readies no maintenance, which takes a row of its own: the daemon counts
    /// an executed BEGIN as a job that may have.
    pub(crate) fn put_inode_row(&self, row: InodeRow) -> OverlayResult<()> {
        self.settle_last()?;
        if self.transaction.get() == Transaction::None {
            return self.execute_inode_row(&row);
        }
        *self.last.borrow_mut() = Some(row);
        Ok(())
    }
    /// Executes the row write that waits for the job's next statement.
    pub(crate) fn settle_last(&self) -> OverlayResult<()> {
        if self.last.borrow().is_none() {
            return Ok(());
        }
        match self.last.take() {
            Some(row) => self.execute_inode_row(&row),
            None => Ok(()),
        }
    }
    fn execute_inode_row(&self, row: &InodeRow) -> OverlayResult<()> {
        let (sql, places) = row.write;
        let mut values: [&dyn ToSql; 15] = [&0_i64; 15];
        for (value, place) in values.iter_mut().zip(places) {
            *value = &row.values[*place];
        }
        let bytes = 8 * places.len() as u64;
        let changed = self.execute(StatementKind::Inode, sql, &values[..places.len()], bytes)?;
        if changed != 1 {
            return Err(OverlayError::Invalid("inode row of the running job"));
        }
        Ok(())
    }
    /// Whether the running job has passed admission and begun its
    /// transaction: true from its first writing statement on.
    pub(crate) fn writing(&self) -> bool {
        matches!(
            self.transaction.get(),
            Transaction::Begun | Transaction::Alone
        )
    }
    /// The failure of a write that is not a statement. An unsafe database
    /// state quarantines the connection, as it does for a statement.
    pub(crate) fn failed(&self, cause: OverlayError) -> OverlayError {
        if !cause.unsafe_database_state() {
            return cause;
        }
        // Only a writing job can defer quarantine for capacity classification.
        // Its caller must still establish a whole-job rollback before returning
        // NoSpace. Read failures and non-capacity I/O stay uncertain.
        if self.writing() && cause.capacity_io() {
            match self.allocation.device_full() {
                Ok(true) => return cause,
                Ok(false) => {}
                Err(observation) => {
                    self.quarantined.set(true);
                    return OverlayError::Uncertain {
                        cause: Box::new(cause),
                        completion: Some(Box::new(observation)),
                    };
                }
            }
        }
        self.quarantined.set(true);
        OverlayError::Uncertain {
            cause: Box::new(cause),
            completion: None,
        }
    }
    pub(crate) fn atomic<T>(&self, job: impl FnOnce() -> OverlayResult<T>) -> OverlayResult<T> {
        self.transaction(job)
    }
    pub(crate) fn atomic_cleanup<T>(
        &self,
        job: impl FnOnce() -> OverlayResult<T>,
    ) -> OverlayResult<T> {
        self.transaction(job)
    }
    /// The engine's reply tickets, for the threads that attempt replies.
    pub fn reply_tickets(&self) -> &crate::ReplyTickets {
        &self.tickets
    }
    /// Issues the reply ticket of the running atomic job's publication.
    pub(crate) fn issue(&self, publication: crate::Publication) {
        self.tickets.issue(publication);
        if self.transaction.get() != Transaction::None {
            self.issued.borrow_mut().push(publication.revision);
        }
    }
    /// Allocation-call counters without performing filesystem or SQL I/O.
    pub fn allocation_work(&self) -> crate::AllocationWork {
        self.allocation.work()
    }
    pub fn allocation(&self) -> OverlayResult<crate::AllocationState> {
        self.available()?;
        match self.allocation.state() {
            Ok(state) => Ok(state),
            Err(cause) => {
                self.quarantined.set(true);
                Err(OverlayError::Uncertain {
                    cause: Box::new(cause),
                    completion: None,
                })
            }
        }
    }
    /// Runs one job atomically. Reads before the job's first writing statement
    /// execute in autocommit: this connection is the only one, holds the
    /// exclusive lock and runs one job at a time, so they see the same state.
    /// A job with no SQL writes begins and commits no SQLite transaction.
    fn transaction<T>(&self, job: impl FnOnce() -> OverlayResult<T>) -> OverlayResult<T> {
        #[cfg(windows)]
        {
            let before = self.workspace.get();
            let result = self.run_transaction(job);
            if let Err(failure) = self.finish_record(before) {
                self.quarantined.set(true);
                let (cause, completion) = match result {
                    Err(cause) => (cause, Some(Box::new(failure))),
                    Ok(_) => (failure, None),
                };
                return Err(OverlayError::Uncertain {
                    cause: Box::new(cause),
                    completion,
                });
            }
            result
        }
        #[cfg(not(windows))]
        self.run_transaction(job)
    }
    fn run_transaction<T>(&self, job: impl FnOnce() -> OverlayResult<T>) -> OverlayResult<T> {
        self.available()?;
        if self.transaction.get() != Transaction::None {
            return Err(OverlayError::Invalid("nested transaction"));
        }
        self.transaction.set(Transaction::Wanted);
        self.release_step.set(true);
        let (orphans, pieces, written, mount) = (
            self.orphan_seen.get(),
            self.pieces_seen.get(),
            self.overlay_write_seen(),
            self.open.borrow().mount,
        );
        let workspace = self.workspace.get();
        let result = job().and_then(|value| {
            #[cfg(windows)]
            self.save_revision(workspace)?;
            if self.last.borrow().is_some() && self.transaction.get() == Transaction::Wanted {
                #[cfg(windows)]
                self.invalidate_record()?;
                self.transaction.set(Transaction::Alone);
            }
            self.settle_last().map(|()| value)
        });
        self.last.take();
        let issued = std::mem::take(&mut *self.issued.borrow_mut());
        let begun = self.transaction.get() == Transaction::Begun;
        let wrote = self.writing();
        let failed = match result {
            Ok(value) if begun => match self.execute(StatementKind::Commit, "COMMIT", &[], 0) {
                Ok(_) => {
                    self.transaction.set(Transaction::None);
                    self.open.borrow_mut().commit();
                    return Ok(value);
                }
                Err(cause) if cause.is_sqlite_full() || cause.capacity_io() => cause,
                Err(cause) => {
                    self.transaction.set(Transaction::None);
                    self.quarantined.set(true);
                    return Err(OverlayError::Uncertain {
                        cause: Box::new(cause),
                        completion: None,
                    });
                }
            },
            Ok(value) => {
                self.transaction.set(Transaction::None);
                self.open.borrow_mut().commit();
                return Ok(value);
            }
            Err(cause) => self.failed(cause),
        };
        self.transaction.set(Transaction::None);
        self.forget_rows();
        if self.quarantined.get() {
            return Err(failed);
        }
        if begun && !self.connection.is_autocommit() {
            // One rollback attempt, only when SQLite has not already rolled
            // back the transaction. A failed rollback retains both causes.
            if let Err(completion) = self.execute(StatementKind::Rollback, "ROLLBACK", &[], 0) {
                self.quarantined.set(true);
                return Err(OverlayError::Uncertain {
                    cause: Box::new(failed),
                    completion: Some(Box::new(completion)),
                });
            }
        }
        // Hints and reply tickets revert only after known whole-job failure,
        // including a capacity failure at COMMIT, never on an unknown outcome.
        self.orphan_seen.set(orphans);
        self.pieces_seen.set(pieces);
        if !written {
            self.touched.take();
        }
        self.open.borrow_mut().rollback();
        self.open.borrow_mut().mount = mount;
        self.workspace.set(workspace);
        for revision in issued {
            self.tickets.withdraw(revision);
        }
        if wrote {
            if let Err(observation) = self.allocation.state() {
                self.quarantined.set(true);
                return Err(OverlayError::Uncertain {
                    cause: Box::new(failed),
                    completion: Some(Box::new(observation)),
                });
            }
        }
        if failed.capacity_io() {
            Err(OverlayError::NoSpace {
                cause: Box::new(failed),
            })
        } else {
            Err(failed)
        }
    }
    /// Admission and BEGIN for the first writing statement of an atomic job,
    /// before that statement executes. A failure is returned by that statement
    /// and leaves no transaction open.
    fn begin(&self) -> OverlayResult<()> {
        let Transaction::Wanted = self.transaction.get() else {
            return Ok(());
        };
        #[cfg(windows)]
        self.invalidate_record()?;
        // BEGIN IMMEDIATE is itself a writing statement.
        self.transaction.set(Transaction::Beginning);
        let begun = self.execute(StatementKind::Begin, "BEGIN IMMEDIATE", &[], 0);
        self.transaction.set(match begun {
            Ok(_) => Transaction::Begun,
            Err(_) => Transaction::Wanted,
        });
        begun.map(|_| ())
    }
}
pub(crate) fn integer(value: u64) -> OverlayResult<i64> {
    i64::try_from(value).map_err(|_| OverlayError::Invalid("SQLite signed identity/offset"))
}

pub(crate) fn unsigned(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(column)?;
    u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(column, value))
}
