//! A write transaction of one statement as one message: `BEGIN` with the
//! generation fence and an attempt token, the statement, and a `COMMIT` that
//! checks the token, in one round trip once the statement is prepared. A row
//! it locks is locked while the server works, not while replies travel.
//!
//! The statement's last parameter is the token. It must compare it with the
//! transaction's before it writes anything ([`ATTEMPT`]): if `BEGIN` failed,
//! the statement runs on its own, finds no token and fails. A refusal writes
//! nothing, and the `COMMIT` ends the aborted transaction. A lost reply
//! quarantines the session and answers unknown; nothing is resent.
use super::{
    attempt::nonce,
    connection::Session,
    pipeline::{Refusal, Reply, Request},
    profile::barrier_leftover,
};
use crate::backend::error::BackendError;
use postgres::{error::SqlState, types::ToSql, Row, SimpleQueryMessage};
use std::sync::atomic::Ordering;

/// The condition on parameter `n`, the attempt's token.
pub(crate) fn token(n: usize) -> String {
    format!("1/(current_setting('layerfs.attempt',true) IS NOT DISTINCT FROM ${n}::text)::int=1")
}

/// Runs `sql` with `params` and the token in a transaction begun by `begin`,
/// and answers its rows once it has committed. `bytes` is what the
/// parameters bind.
pub(crate) fn run(
    session: &Session,
    begin: &str,
    sql: &str,
    params: &[&(dyn ToSql + Sync)],
    bytes: u64,
) -> Result<Vec<Row>, BackendError> {
    let generation = session.incarnation.load(Ordering::SeqCst);
    let schema = &session.settings.schema;
    let attempt = nonce();
    // The fence is a request of its own: its division fails when the
    // generation moved, and every later request with it.
    let fence = format!(
        "SELECT CASE WHEN g IS NULL THEN (32768 + (g IS NULL)::int)::smallint::int \
         ELSE 1/(g={generation})::int END FROM \
         (SELECT (SELECT catalog_incarnation FROM {schema}.history_meta WHERE id=1) AS g) m; \
         SELECT set_config('layerfs.attempt','{attempt}',true)"
    );
    let commit = format!(
        "SELECT current_setting('layerfs.attempt',true) WHERE \
         1/(current_setting('layerfs.attempt',true) IS NOT DISTINCT FROM '{attempt}')::int=1; \
         COMMIT"
    );
    let params = [params, &[&attempt]].concat();
    let requests = [
        Request::Simple(begin),
        Request::Simple(&fence),
        Request::Statement {
            sql,
            params: &params,
            bytes: bytes + attempt.len() as u64,
        },
        Request::Simple(&commit),
    ];
    let cleanup = format!("; ROLLBACK{}", barrier_leftover(schema));
    let outcome = session.pipeline_judged(&requests, &cleanup, |replies, trusted| {
        let answer = decide(replies, trusted, &attempt);
        let unknown = matches!(answer, Err(BackendError::Unknown));
        (answer, unknown)
    })?;
    session.count_fused(outcome.is_ok());
    outcome
}

fn decide(
    replies: Vec<Result<Reply, Refusal>>,
    trusted: bool,
    attempt: &str,
) -> Result<Vec<Row>, BackendError> {
    if !trusted {
        return Err(BackendError::Unknown);
    }
    for (index, reply) in replies.iter().enumerate() {
        if let Err(refusal) = reply {
            return Err(match &refusal.code {
                Some(code) if index == 1 && *code == SqlState::DIVISION_BY_ZERO => {
                    BackendError::Stale
                }
                Some(_) => refusal.error,
                None if !refusal.sent => refusal.error,
                None => BackendError::Unknown,
            });
        }
    }
    let mut replies = replies.into_iter().flatten();
    let (
        Some(Reply::Messages(_)),
        Some(Reply::Messages(fence)),
        Some(Reply::Rows(rows)),
        Some(Reply::Messages(commit)),
    ) = (
        replies.next(),
        replies.next(),
        replies.next(),
        replies.next(),
    )
    else {
        return Err(BackendError::Unknown);
    };
    use SimpleQueryMessage::{CommandComplete, Row, RowDescription};
    let valid_fence = matches!(
        fence.as_slice(),
        [RowDescription(_), Row(ok), CommandComplete(1), RowDescription(_), Row(token), CommandComplete(1)]
            if ok.try_get(0).ok().flatten() == Some("1")
            && token.try_get(0).ok().flatten() == Some(attempt)
    );
    let valid_commit = matches!(
        commit.as_slice(),
        [RowDescription(_), Row(token), CommandComplete(1), CommandComplete(0)]
            if token.try_get(0).ok().flatten() == Some(attempt)
    );
    match valid_fence && valid_commit {
        true => Ok(rows),
        false => Err(BackendError::Unknown),
    }
}
