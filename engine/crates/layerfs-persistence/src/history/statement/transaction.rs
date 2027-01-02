//! Shared history transaction facade; backend owns acknowledgement and errors.
use super::{super::provider::HistoryProvider, bindings::Parameters};
use crate::backend::postgresql::{history::binding_append, session::transaction::Mode};
use crate::backend::seam::{Param, Record};
use crate::backend::{Column, Engine, HistoryStatements, Mechanics};
use crate::gc::admission::authority::SqliteRelease;
use crate::gc::fence::{HOLDER_GONE, LABEL_LIVE};
use layerfs_history::HistoryResult;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
/// A statement [`Transaction::ahead`] announces: its key and parameters.
pub(crate) type Asked = (&'static str, Vec<Param>);
/// Answers by statement and parameters.
type Seen = RefCell<HashMap<(String, Vec<Param>), Vec<Record>>>;
pub(crate) struct Transaction<'a> {
    backend: &'a dyn HistoryStatements,
    /// The answers so far, when the caller asked to keep them.
    seen: Option<Seen>,
    /// The writer's own label, until the first statement has read it.
    holder: Cell<Option<layerfs_history::WriterLabel>>,
}
impl<'a> Transaction<'a> {
    pub(crate) fn new(backend: &'a dyn HistoryStatements) -> Self {
        Self::held(backend, None)
    }
    /// The write transaction of a call that registered the label `holder`:
    /// its first statement reads that label, and one no longer live refuses
    /// with [`HOLDER_GONE`] before the transaction writes. The question goes
    /// in one message with the statements that follow it, so it costs no
    /// round trip.
    pub(crate) fn held(
        backend: &'a dyn HistoryStatements,
        holder: Option<layerfs_history::WriterLabel>,
    ) -> Self {
        let (seen, holder) = (None, Cell::new(holder));
        Self {
            backend,
            seen,
            holder,
        }
    }
    /// Announces `next`, after the question about the label if it is still
    /// to be asked, and answers that question.
    fn announce(&self, mut next: Vec<(&str, Vec<Param>)>) -> HistoryResult<()> {
        let Some(holder) = self.holder.take() else {
            return self.backend.history_ahead(next).map_err(Into::into);
        };
        let label = vec![
            Param::Bytes(holder.op.to_vec()),
            Param::I64(holder.generation),
        ];
        next.insert(0, (LABEL_LIVE, label.clone()));
        self.backend.history_ahead(next)?;
        match self.backend.history(LABEL_LIVE, label)?.is_empty() {
            true => Err(HOLDER_GONE),
            false => Ok(()),
        }
    }
    /// This read transaction for one question whose parts read the same
    /// rows: a statement asked again answers what it answered, as it would
    /// from the transaction's one snapshot. For reads only.
    pub(crate) fn remembering(&self) -> Self {
        let seen = Some(Seen::default());
        Self {
            backend: self.backend,
            seen,
            holder: self.holder.clone(),
        }
    }
    pub(crate) fn query(&self, key: &str, params: impl Parameters) -> HistoryResult<Vec<Record>> {
        let params = params.into_params();
        if self.holder.get().is_some() {
            self.announce(vec![(key, params.clone())])?;
        }
        let Some(seen) = &self.seen else {
            return self.backend.history(key, params).map_err(Into::into);
        };
        let asked = (key.to_owned(), params);
        if let Some(rows) = seen.borrow().get(&asked) {
            return Ok(rows.clone());
        }
        let rows = self.backend.history(key, asked.1.clone())?;
        seen.borrow_mut().insert(asked, rows.clone());
        Ok(rows)
    }
    pub(crate) fn execute(&self, key: &str, params: impl Parameters) -> HistoryResult<usize> {
        self.query(key, params).map(|r| r.len())
    }
    /// Announces the statements the caller asks next, in their order
    /// ([`HistoryStatements::history_ahead`]). `statements` is built only for
    /// an engine that then sends them in one message.
    pub(crate) fn ahead(&self, statements: impl FnOnce() -> Vec<Asked>) -> HistoryResult<()> {
        if self.backend.sends_ahead() {
            self.announce(statements())?;
        }
        Ok(())
    }
    /// Reads `statements` in one message and keeps their answers, for one
    /// question ([`Self::remembering`]) that asks each of them, but not one
    /// after the other. Nothing where every statement goes alone.
    pub(crate) fn learn<I>(&self, statements: impl FnOnce() -> I) -> HistoryResult<()>
    where
        I: Iterator<Item = Asked>,
    {
        let Some(seen) = self.seen.as_ref().filter(|_| self.backend.sends_ahead()) else {
            return Ok(());
        };
        let mut new: Vec<Asked> = Vec::new();
        for (key, params) in statements() {
            let known = seen
                .borrow()
                .contains_key(&(key.to_owned(), params.clone()));
            if !known && !new.contains(&(key, params.clone())) {
                new.push((key, params));
            }
        }
        self.backend.history_ahead(new.clone())?;
        for (key, params) in new {
            self.query(key, params)?;
        }
        Ok(())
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
    pub(crate) fn orphans(&self) -> std::sync::MutexGuard<'_, Vec<SqliteRelease>> {
        self.orphans.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub(crate) fn read<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> HistoryResult<T>,
    ) -> HistoryResult<T> {
        match &self.engine {
            Engine::Sqlite(session) => self
                .sqlite_read_session(session)
                .run(false, |b| f(&Transaction::new(b))),
            Engine::Postgres(session) => session.run(false, |b| f(&Transaction::new(b))),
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
                .run(false, |b| f(&Transaction::new(b))),
            Engine::Postgres(session) => session.read_statement(|b| f(&Transaction::new(b))),
        }
    }
    /// Migrate a read to a single autocommit statement without extending the
    /// existing reopen-and-replay exception to this call.
    pub(crate) fn read_statement_once<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> HistoryResult<T>,
    ) -> HistoryResult<T> {
        match &self.engine {
            Engine::Postgres(session) => {
                session.run_as(Mode::Statement, |b| f(&Transaction::new(b)))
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
                .read_statement(|b| f(&Transaction::new(b))),
            _ => self.read_statement(f),
        }
    }
    /// One history write transaction. On SQLite it first deletes the intents
    /// still matching an earlier refused release ([`HistoryProvider::orphans`]). They
    /// stay listed for the next write unless it commits.
    pub(crate) fn write<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> HistoryResult<T>,
    ) -> HistoryResult<T> {
        match &self.engine {
            Engine::Sqlite(session) => {
                let mut deleted = Vec::new();
                let written = self.sqlite_write_session(session)?.run(true, |b| {
                    let tx = Transaction::new(b);
                    // Read and shortened under the writer lane: outside it,
                    // another write could register a listed op again, or miss
                    // one that this write failed to delete.
                    let orphans = self.orphans().clone();
                    for orphan in &orphans {
                        orphan.release_if_unchanged(&tx)?;
                    }
                    let value = f(&Transaction::held(b, self.holder))?;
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
            Engine::Postgres(session) => {
                session.run(true, |b| f(&Transaction::held(b, self.holder)))
            }
        }
    }
    /// Operator repair must check the selected row before deleting it and
    /// must leave other rows alone. Keep SQLite's queued owner releases for
    /// an ordinary write, even when the selected op is itself in the queue.
    pub(crate) fn write_repair<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> HistoryResult<T>,
    ) -> HistoryResult<T> {
        match &self.engine {
            Engine::Sqlite(session) => self
                .sqlite_write_session(session)?
                .run(true, |b| f(&Transaction::held(b, self.holder))),
            Engine::Postgres(_) => self.write(f),
        }
    }
    /// One history write that needs nothing from the lane: binding hints and
    /// file digests are lookup aids, and nothing of them needs publications
    /// kept out while they are written. A hint block is only appended, a
    /// digest row is replaced by an upsert, and a Save's construction reads
    /// digests in one autocommit statement ([`Self::read_statement`]).
    /// PostgreSQL runs it as a plain publication, fenced and under
    /// `lock_timeout` but with no lane row ([`Mode::Admit`]), so no Branch
    /// waits for it; inside a lane this thread holds it is a nested write
    /// there, as before. SQLite has one writer, where it is [`Self::write`].
    pub(crate) fn write_admit<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> HistoryResult<T>,
    ) -> HistoryResult<T> {
        match &self.engine {
            Engine::Postgres(session) if binding_append::eligible(session)? => {
                session.run_as(Mode::Admit, |b| f(&Transaction::new(b)))
            }
            _ => self.write(f),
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
                .run(true, |b| f(&Transaction::new(b))),
            Engine::Postgres(session) => session.run_snapshot(|b| f(&Transaction::new(b))),
        }
    }
}
