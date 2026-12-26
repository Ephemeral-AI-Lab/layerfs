//! Statements a transaction asks one after the other whatever each answers,
//! sent in one message (`HistoryStatements::history_ahead`): one round trip
//! instead of one each.
//!
//! The server runs them in the order they were sent, each as its own
//! statement of the same transaction: under `READ COMMITTED` each still sees
//! what had committed when it began, as when the client waited for the reply
//! before it. The body asks for each as it always did and gets that
//! statement's own rows or refusal; one the server skipped because an
//! earlier one failed answers what it would have answered after it.
//!
//! A reply is used only while the body asks exactly what was sent, in that
//! order. A statement that is not the next one is sent on its own and drops
//! the replies left, so none is used after a statement it did not foresee.
//! Dropping a write would leave its effect unnoticed: that refuses the
//! transaction, which rolls back. Nothing outlives the transaction.
use super::{
    driver::Error,
    pipeline::{Bound, Reply},
    rows,
    transaction::Transaction,
};
use crate::backend::{error::BackendError, seam::Param};
use postgres::{types::ToSql, Row};
use std::{collections::VecDeque, time::Instant};

/// One statement sent ahead with its reply.
struct Sent {
    sql: String,
    params: Vec<Param>,
    reply: Result<Vec<Row>, Error>,
}

/// The replies the body has not asked for yet, the next one first.
#[derive(Default)]
pub(crate) struct Ahead(VecDeque<Sent>);

impl Ahead {
    /// The reply to `sql` with `params` when that was sent next. Any other
    /// statement drops what is left ([`Self::end`]).
    pub(super) fn next(
        &mut self,
        sql: &str,
        params: &[Param],
    ) -> Result<Option<Result<Vec<Row>, Error>>, BackendError> {
        match self.0.pop_front() {
            None => Ok(None),
            Some(sent) if sent.sql == sql && sent.params == params => Ok(Some(sent.reply)),
            Some(other) => {
                self.0.push_front(other);
                self.end().map(|()| None)
            }
        }
    }
    /// Drops the replies nobody asked for; `Integrity` when one is a
    /// write's.
    pub(super) fn end(&mut self) -> Result<(), BackendError> {
        let wrote = self.0.iter().any(|sent| !sent.sql.starts_with("SELECT"));
        self.0.clear();
        match wrote {
            true => Err(BackendError::Integrity),
            false => Ok(()),
        }
    }
}

impl Transaction<'_> {
    /// Sends `statements` in one message and keeps the replies for the
    /// requests that follow ([`Ahead`]). Those not yet prepared on this
    /// connection are prepared first, all in one message of their own.
    /// Outside a transaction, and for a statement whose parameters do not
    /// fit, nothing is sent: the request itself is answered as always.
    pub(crate) fn send_ahead(
        &self,
        statements: Vec<(String, Vec<Param>)>,
    ) -> Result<(), BackendError> {
        self.ahead.borrow_mut().end()?;
        if !self.in_transaction() || statements.len() < 2 {
            return Ok(());
        }
        let started = Instant::now();
        let mut state = self.state.borrow_mut();
        let texts: Vec<&str> = statements.iter().map(|(sql, _)| sql.as_str()).collect();
        let prepared = state.statements_in(&texts, None);
        let prepared = self.checked(prepared)?;
        let mut bound = Vec::with_capacity(statements.len());
        for ((_, params), statement) in statements.iter().zip(&prepared) {
            let types = statement.params();
            let values: Result<Vec<_>, _> = (params.iter().cloned().zip(types))
                .map(|(param, ty)| rows::bind(param, ty).map(|(value, _)| value))
                .collect();
            match values {
                Ok(values) if values.len() == types.len() => bound.push(values),
                _ => return Ok(()),
            }
        }
        let bound: Vec<Vec<&(dyn ToSql + Sync)>> = bound
            .iter()
            .map(|values| values.iter().map(|value| value.as_ref()).collect())
            .collect();
        let requests: Vec<Bound<'_>> = (prepared.iter().zip(&bound))
            .map(|(statement, params)| Bound::Prepared(statement, params))
            .collect();
        let flight = state.client.pipeline(&requests);
        let flight = self.checked(flight)?;
        state.work.round_trips += u64::from(flight.sent != 0);
        state.work.statement_ns += started.elapsed().as_nanos() as u64;
        let sent = flight.sent;
        let replies = flight.replies.into_iter().enumerate();
        let kept = statements
            .into_iter()
            .zip(replies)
            .map(|((sql, params), (index, reply))| Sent {
                sql,
                params,
                reply: match reply {
                    Ok(Reply::Rows(rows)) => Ok(rows),
                    Ok(Reply::Messages(_)) => Err(Error::Unsent),
                    Err(error) if index >= sent => Err(error.unsent()),
                    Err(error) => Err(error),
                },
            });
        self.ahead.borrow_mut().0.extend(kept);
        Ok(())
    }
}
