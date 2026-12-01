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
        f: impl FnOnce(&Transaction<'_>) -> HistoryResult<T>,
    ) -> HistoryResult<T> {
        match &self.engine {
            Engine::Sqlite(session) => self
                .sqlite_read_session(session)
                .run(false, |b| f(&Transaction { backend: b })),
            Engine::Postgres(session) => session.read_statement(|b| f(&Transaction { backend: b })),
        }
    }
    /// One mount-path read statement: on a writable PostgreSQL session runs on
    /// the dedicated admission peer (#862 Option C) so `Store::bind`'s
    /// snapshot never waits behind a publication write in the writer's FIFO.
    pub(crate) fn read_mount_statement<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> HistoryResult<T>,
    ) -> HistoryResult<T> {
        match &self.engine {
            Engine::Sqlite(session) => self
                .sqlite_read_session(session)
                .run(false, |b| f(&Transaction { backend: b })),
            Engine::Postgres(session) if session.writable => session
                .mount_session()?
                .read_statement(|b| f(&Transaction { backend: b })),
            Engine::Postgres(session) => session.read_statement(|b| f(&Transaction { backend: b })),
        }
    }
    /// Uses the admission peer's prepared `branch_snapshot` when already open
    /// and outside a held lane, keeping `commit.up_to_date` prepare-free.
    pub(crate) fn read_snapshot_statement<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> HistoryResult<T>,
    ) -> HistoryResult<T> {
        match &self.engine {
            Engine::Sqlite(session) => self
                .sqlite_read_session(session)
                .run(false, |b| f(&Transaction { backend: b })),
            Engine::Postgres(session)
                if session.writable && !session.admission.held_by_caller()? =>
            {
                if let Some(peer) = session.mount_session_if_open() {
                    peer.read_statement(|b| f(&Transaction { backend: b }))
                } else {
                    session.read_statement(|b| f(&Transaction { backend: b }))
                }
            }
            Engine::Postgres(session) => session.read_statement(|b| f(&Transaction { backend: b })),
        }
    }
    pub(crate) fn write<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> HistoryResult<T>,
    ) -> HistoryResult<T> {
        match &self.engine {
            Engine::Sqlite(session) => self
                .sqlite_write_session(session)?
                .run(true, |b| f(&Transaction { backend: b })),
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
