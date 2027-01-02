//! Statement-cache helpers and aggregate diagnostics for PostgreSQL sessions.
use super::connection::{Session, State, STATEMENT_CACHE};
use crate::backend::error::BackendError;
use crate::SqlWork;
use postgres::Statement;
use std::sync::atomic::Ordering;

impl State {
    pub(super) fn cached_statement(&self, sql: &str) -> Option<&Statement> {
        self.statements.get(sql).map(|(statement, _)| statement)
    }

    pub(super) fn insert_statement(&mut self, sql: String, statement: Statement) {
        if !self.statements.contains_key(&sql) && self.statements.len() >= STATEMENT_CACHE {
            if let Some(evict) = self
                .statements
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(key, _)| key.clone())
            {
                self.statements.remove(&evict);
            }
        }
        let stamp = self.statement_clock.wrapping_add(1);
        self.statement_clock = stamp;
        self.statements.insert(sql, (statement, stamp));
    }
}

impl Session {
    pub(crate) fn diagnostics(&self) -> Result<SqlWork, BackendError> {
        let mut work = {
            let state = self.state.lock().map_err(|_| BackendError::Unknown)?;
            let mut work = state.work;
            work.connects += self.lane_work.connects.load(Ordering::Relaxed);
            work.connect_ns += self.lane_work.connect_ns.load(Ordering::Relaxed);
            work.probe_connects += self.lane_work.probe_connects.load(Ordering::Relaxed);
            work.round_trips += self.lane_work.round_trips.load(Ordering::Relaxed);
            work
        };
        if let Some(peer) = self.mount_session_if_open() {
            work.accumulate(&peer.diagnostics()?);
        }
        // Under this lock a peer is either still listed (its lease has not
        // dropped) or its work is in `publication_closed`, never both. The
        // lock is held across each peer's own diagnostics, which may wait out
        // a wave that peer is publishing (`run_ordered`); a lease that drops
        // meanwhile waits too. Nothing under it waits for this lock, so it
        // only delays. A poisoned lock still holds whole counters.
        let closed = self
            .publication_closed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        work.accumulate(&closed);
        for peer in self.publication_sessions_open() {
            work.accumulate(&peer.diagnostics()?);
        }
        drop(closed);
        Ok(work)
    }
}
