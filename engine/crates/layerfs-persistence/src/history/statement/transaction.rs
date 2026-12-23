//! Shared history transaction facade; backend owns acknowledgement and errors.
use super::{super::provider::HistoryProvider, bindings::Parameters};
use crate::backend::seam::Record;
use crate::backend::{Column, Engine, HistoryStatements, Mechanics};
use layerfs_history::HistoryResult;
pub(crate) struct Transaction<'a> {
    backend: &'a dyn HistoryStatements,
}
impl<'a> Transaction<'a> {
    pub(crate) fn new(backend: &'a dyn HistoryStatements) -> Self {
        Self { backend }
    }
    pub(crate) fn query(&self, key: &str, params: impl Parameters) -> HistoryResult<Vec<Record>> {
        self.backend
            .history(key, params.into_params())
            .map_err(Into::into)
    }
    pub(crate) fn execute(&self, key: &str, params: impl Parameters) -> HistoryResult<usize> {
        self.query(key, params).map(|r| r.len())
    }
    /// The same transaction's physical object and metadata access.
    pub(crate) fn mechanics(&self) -> &dyn Mechanics {
        self.backend.mechanics()
    }
    /// The engine's array form of a statement, if it has one.
    pub(crate) fn arrays(
        &self,
        key: &str,
        columns: Vec<Column>,
    ) -> Option<HistoryResult<Vec<Record>>> {
        self.backend
            .history_arrays(key, columns)
            .map(|result| result.map_err(Into::into))
    }
}
impl HistoryProvider {
    pub(crate) fn orphans(&self) -> std::sync::MutexGuard<'_, Vec<[u8; 16]>> {
        self.orphans.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub(crate) fn read<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> HistoryResult<T>,
    ) -> HistoryResult<T> {
        match &self.engine {
            Engine::Sqlite(session) => self
                .sqlite_read_session(session)
                .run(false, |b| f(&Transaction { backend: b })),
            Engine::Postgres(session) => session.run(false, |b| f(&Transaction { backend: b })),
        }
    }
    /// One read statement in its own snapshot. On PostgreSQL it runs alone,
    /// without `BEGIN`/`COMMIT` round trips, and its text names the schema; a
    /// second statement is refused. SQLite runs it in one read transaction,
    /// where a body may fall back to several statements (`digests::roots`).
    pub(crate) fn read_statement<T>(
        &self,
        mut f: impl FnMut(&Transaction<'_>) -> HistoryResult<T>,
    ) -> HistoryResult<T> {
        match &self.engine {
            Engine::Sqlite(session) => self
                .sqlite_read_session(session)
                .run(false, |b| f(&Transaction { backend: b })),
            Engine::Postgres(session) => session.read_statement(|b| f(&Transaction { backend: b })),
        }
    }
    /// Migrate a read to a single autocommit statement without extending the
    /// existing reopen-and-replay exception to this call.
    pub(crate) fn read_statement_once<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> HistoryResult<T>,
    ) -> HistoryResult<T> {
        use crate::backend::postgresql::session::transaction::Mode;

        match &self.engine {
            Engine::Postgres(session) => {
                session.run_as(Mode::Statement, |b| f(&Transaction { backend: b }))
            }
            Engine::Sqlite(_) => self.read(f),
        }
    }
    /// One mount-path read statement (a Workspace's snapshot by id or by
    /// name). On a writable PostgreSQL session it runs on the mount admission
    /// peer (#862 Option C, opened here on first use), so a mount never waits
    /// behind a publication write in the writer's queue. A Commit's head read
    /// (`branch_snapshot`) stays on the writer.
    pub(crate) fn read_mount_statement<T>(
        &self,
        mut f: impl FnMut(&Transaction<'_>) -> HistoryResult<T>,
    ) -> HistoryResult<T> {
        match &self.engine {
            Engine::Postgres(session) if session.writable => session
                .mount_session()?
                .read_statement(|b| f(&Transaction { backend: b })),
            _ => self.read_statement(f),
        }
    }
    /// One history write transaction. On SQLite it first deletes the intents
    /// an earlier release left as orphans ([`HistoryProvider::orphans`]). They
    /// stay listed for the next write unless it commits.
    pub(crate) fn write<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> HistoryResult<T>,
    ) -> HistoryResult<T> {
        match &self.engine {
            Engine::Sqlite(session) => {
                let mut deleted = Vec::new();
                let written = self.sqlite_write_session(session)?.run(true, |b| {
                    let tx = Transaction { backend: b };
                    // Read and shortened under the writer lane: outside it,
                    // another write could register a listed op again, or miss
                    // one that this write failed to delete.
                    let orphans = self.orphans().clone();
                    for op in &orphans {
                        crate::gc::admission::intents::release_in(&tx, op)?;
                    }
                    let value = f(&tx)?;
                    self.orphans().retain(|op| !orphans.contains(op));
                    deleted = orphans;
                    Ok(value)
                });
                if written.is_err() {
                    // Only a refused or unknown COMMIT has any to put back.
                    self.orphans().append(&mut deleted);
                }
                written
            }
            Engine::Postgres(session) => session.run(true, |b| f(&Transaction { backend: b })),
        }
    }
    /// The mark's write: one fixed repeatable-read snapshot on PostgreSQL
    /// without the publication lane, and the ordinary implicit write
    /// transaction on SQLite (whose single writer is already the exclusion).
    /// Only `kept_node` rows are written, so publications into other tables
    /// never wait for a mark, and a second mark is the only row contention.
    pub(crate) fn write_snapshot<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> HistoryResult<T>,
    ) -> HistoryResult<T> {
        match &self.engine {
            Engine::Sqlite(session) => self
                .sqlite_write_session(session)?
                .run(true, |b| f(&Transaction { backend: b })),
            Engine::Postgres(session) => session.run_snapshot(|b| f(&Transaction { backend: b })),
        }
    }
}
