//! A mounted Workspace's owner release on PostgreSQL as one pipelined
//! message (#768 step C, #862): a short `READ COMMITTED` transaction with
//! `synchronous_commit`, `lock_timeout` and `layerfs.attempt` (`BEGIN` batch),
//! the fenced `DELETE … RETURNING` (`gc_intent_release_owner`), `COMMIT`, and,
//! when this session holds the op's keys, the unlock (`sql/postgresql/mount/unlock.sql`),
//! each request in its own `Sync`, one round trip.
//!
//! Bounding the `DELETE` with `SET LOCAL lock_timeout` prevents an operator
//! lock on `gc_intent` or `history_meta` from stalling unmount indefinitely:
//! SQLSTATE `55P03` maps to `HistoryError::Busy` without quarantining the
//! session. Because `set_config('layerfs.released', ..., false)` is
//! transactional in PostgreSQL, an aborted or rolled-back transaction undoes
//! the token, so the pipelined `unlock` sees no match and returns zero rows;
//! the session keeps its keys held with the op.
//!
//! | Begin | Delete | Commit | Unlock | Answer | Keys |
//! | --- | --- | --- | --- | --- | --- |
//! | ok | ran (generation matches) | ok | one row per key | `Ok` | given back |
//! | ok | ran, row already gone | ok | one row per key | `Ok` | given back |
//! | ok | stale (generation moved) | ok | no row | `StaleStore` | kept with the op |
//! | ok | `55P03` / definite SQLSTATE | rolled back | no row | `Busy` / that refusal | kept with the op |
//! | definite SQLSTATE | no-op (attempt false) | ok | no row | that refusal | kept with the op |
//! | ok | ran | definite SQLSTATE | no row | that refusal | kept with the op |
//! | ok | ran | ok | refused, 0 rows, or reply lost | `Ok` | unknown: quarantined |
//! | any lost reply / unknown SQLSTATE | — | — | — | `UnknownOutcome` | unknown: quarantined |
//!
//! Nothing is resent: an unknown outcome quarantines the session while its
//! lock is still held (`Session::decided_turn`).
use super::super::session::attempt::nonce;
use super::statements;
use crate::backend::error::{BackendError, TRANSACTION_POOLED};
use crate::backend::postgresql::session::{
    connection::{Session, SessionKey, State},
    pipeline::{count_transaction, Refusal, Reply, Request},
    rows,
};
use layerfs_history::error::HistoryError;
use postgres::types::ToSql;
use std::sync::atomic::Ordering;

const UNLOCK: &str = include_str!("../../../../sql/postgresql/mount/unlock.sql");

/// SQL prefix on the finalizer's prepare, delete and commit. Status looks
/// for an active statement with this prefix on the recorded backend.
pub(crate) const COMPACTION_RELEASE_MARKER: &str = "/* layerfs compaction release */ ";

/// The release's unlock, its schema named.
pub(crate) fn unlock_sql(schema: &str) -> String {
    UNLOCK.replace("{s}", schema)
}

fn delete_sql(schema: &str) -> Result<String, BackendError> {
    statements::bare("gc_intent_release_owner")
        .map(|sql| sql.replace("{s}", schema))
        .ok_or(BackendError::Integrity)
}

fn begin_sql(session: &Session, attempt: &str) -> String {
    format!(
        concat!(
            "BEGIN ISOLATION LEVEL READ COMMITTED; ",
            "SET LOCAL synchronous_commit TO {}; ",
            "SET LOCAL lock_timeout TO {}; ",
            "SELECT set_config('layerfs.attempt','{}',true)",
        ),
        session.settings.synchronous_commit.setting(),
        session.settings.lock_timeout_ms,
        attempt,
    )
}

/// How one owner release ended.
pub(crate) struct Released {
    /// The delete's answer, as the statement-by-statement release gave it.
    pub(crate) answer: Result<(), HistoryError>,
    /// Whether the session still holds the op's keys (the unlock gave
    /// nothing back): the caller keeps them with the op.
    pub(crate) kept: bool,
}

/// Sends one owner release of `op_id` (see the module documentation), with
/// the unlock of the keys this session holds for it. The op is taken from
/// `held_ops` inside the release's own writer turn, after the session is
/// ready (a reopen there took its keys again), and put back there when the
/// unlock gave nothing back, before the turn ends: no reopen sees the op
/// half released. A turn refused on a quarantined writer sends nothing; the
/// closed connection gave the op's keys back, so the op leaves `held_ops`
/// (no reopen takes them again) and its row, which its owner has given up,
/// is an orphan the next reopen deletes (`session/reopen.rs`). `Err` only
/// when nothing was sent.
pub(crate) fn release(session: &Session, op_id: &[u8; 16]) -> Result<Released, BackendError> {
    release_inner(session, op_id, false, None)
}

/// Project receipts can be registered again while an old release is in flight.
pub(crate) fn release_project(
    session: &Session,
    label: layerfs_history::WriterLabel,
) -> Result<(), HistoryError> {
    release_inner(session, &label.op, false, Some(label.generation))?.answer
}

/// Atomically removes the completed round and its admission row before
/// giving back the connection's advisory keys. If the delete aborts, the
/// round remains recoverable and the release token cannot unlock the keys.
pub(crate) fn release_compaction(session: &Session, op_id: &[u8; 16]) -> Result<(), HistoryError> {
    release_inner(session, op_id, true, None)?.answer
}

fn release_inner(
    session: &Session,
    op_id: &[u8; 16],
    compaction: bool,
    registration: Option<i64>,
) -> Result<Released, BackendError> {
    let expected = i64::try_from(session.incarnation.load(Ordering::SeqCst))
        .map_err(|_| BackendError::Integrity)?;
    let schema = session.settings.schema.as_str();
    let mut delete = delete_sql(schema)?;
    if registration.is_some() {
        // Never unlock a newer registration on the same session. The receipt,
        // not the ID-only orphan list, owns recovery after a lost response.
        delete = delete.replace("/* registration */",
            "AND COALESCE(generation, 0) = $5 AND kind = 'removal' AND scope_kind = 'project' AND state = 'live' AND NOT uncertain")
            .replace("/* registered release */", "AND EXISTS (SELECT 1 FROM released)");
    }
    if compaction {
        delete = delete
            .replace(
                "/* compaction finalizer */",
                &format!(
                    "settled AS ( \
                         DELETE FROM {schema}.gc_op \
                          WHERE id=1 AND phase='release' AND op_id=$1 \
                            AND (SELECT ok FROM attempt) \
                            AND (SELECT catalog_incarnation FROM {schema}.history_meta WHERE id=1)=$2 \
                       RETURNING id \
                     ),"
                ),
            )
            .replace("/* completed round */", "AND EXISTS (SELECT 1 FROM settled)")
            .replace(
                "/* finalization attempted */",
                "AND (h.catalog_incarnation <> $2 OR EXISTS (SELECT 1 FROM settled))",
            );
    }
    let unlock = unlock_sql(schema);
    let op = op_id.as_slice();
    let attempt = nonce();
    let token = nonce();
    let mut begin = begin_sql(session, &attempt);
    let commit = compaction.then(|| {
        delete.insert_str(0, COMPACTION_RELEASE_MARKER);
        begin.insert_str(0, COMPACTION_RELEASE_MARKER);
        format!("{COMPACTION_RELEASE_MARKER}COMMIT")
    });
    let mut transaction = None;
    let released = session.decided_turn(|turn| {
        if let Err(error) = turn.ready() {
            if registration.is_none() {
                orphaned(session, op_id);
            }
            return Err(error);
        }
        let keys: Vec<SessionKey> = session.take_op(op_id).unwrap_or_default();
        let (ids, modes): (Vec<i64>, Vec<bool>) = keys.iter().copied().unzip();
        let expected_pid = session.backend_pid.load(Ordering::SeqCst);
        let params: [&(dyn ToSql + Sync); 5] = [&op, &expected, &token, &attempt, &registration];
        let delete_params = &params[..4 + usize::from(registration.is_some())];
        let unlock_params: [&(dyn ToSql + Sync); 4] = [&ids, &modes, &token, &expected_pid];
        let mut requests = vec![
            Request::Simple(&begin),
            Request::Statement {
                sql: &delete,
                params: delete_params,
                bytes: 24
                    + 8 * u64::from(registration.is_some())
                    + token.len() as u64
                    + attempt.len() as u64,
            },
            Request::Simple(commit.as_deref().unwrap_or("COMMIT")),
        ];
        if !keys.is_empty() {
            requests.push(Request::Statement {
                sql: &unlock,
                params: &unlock_params,
                bytes: 9 * ids.len() as u64 + token.len() as u64 + 8,
            });
        }
        let judge = |replies: Vec<Result<Reply, Refusal>>, trusted| {
            transaction = ended(&replies);
            decide(
                session,
                keys.len(),
                expected,
                replies,
                trusted,
                registration.is_some(),
            )
        };
        let released = if compaction {
            turn.send_bounded(&requests, COMPACTION_RELEASE_MARKER, judge)
        } else {
            turn.send(&requests, judge)
        };
        let kept = match &released {
            Ok(released) => released.kept,
            // Nothing was sent: the keys stay held unless the connection
            // closed (a lost prepare reply), which gave them back; the op
            // was taken above, so its row is recorded here directly.
            Err(_) if turn.quarantined() => {
                if registration.is_none() {
                    session.note_orphan(*op_id);
                }
                false
            }
            Err(_) => true,
        };
        if kept && !keys.is_empty() {
            session.hold_op(*op_id, keys);
        }
        released
    })?;
    if let Some(committed) = transaction {
        session.count_fused(committed);
    }
    Ok(released)
}

/// The release transaction's end, from its replies: `None` when its `BEGIN`
/// batch was refused (no transaction began), else whether both its delete and
/// its `COMMIT` answered (a failed delete's `COMMIT` rolls it back).
fn ended(replies: &[Result<Reply, Refusal>]) -> Option<bool> {
    match replies.first()? {
        Ok(_) => Some(matches!(
            (replies.get(1), replies.get(2)),
            (Some(Ok(_)), Some(Ok(_)))
        )),
        Err(_) => None,
    }
}

/// Deletes one orphaned intent row on an already-locked connection state
/// during reopen (`session/reopen.rs` step 4), bounded by `lock_timeout`.
/// Returns `Ok(())` when the server answered definitely (even a non-Busy
/// refusal, matching prior orphan-release semantics), `Err(BackendError::Busy)`
/// on lock timeout so the orphan stays for a later reopen, and
/// `Err(BackendError::Unknown)` when a reply was lost.
pub(crate) fn release_orphan(
    session: &Session,
    state: &mut State,
    op_id: &[u8; 16],
    expected: i64,
    token: &str,
) -> Result<(), BackendError> {
    let delete = delete_sql(session.settings.schema.as_str())?;
    // A new connection has not prepared the delete yet, and parsing it locks
    // `gc_intent` before the flight's `lock_timeout` is set: prepare it under
    // the same bound, so an operator lock refuses it `Busy` instead of
    // holding the reopen. A lost reply is `Unknown`; the reopen then fails.
    let bounded = session.settings.bounded_read_begin();
    if let Err(error) = state.statements_in(&[delete.as_str()], Some(&bounded)) {
        return Err(error.backend());
    }
    let attempt = nonce();
    let begin = begin_sql(session, &attempt);
    let op = op_id.as_slice();
    let params: [&(dyn ToSql + Sync); 4] = [&op, &expected, &token, &attempt];
    let requests = [
        Request::Simple(&begin),
        Request::Statement {
            sql: &delete,
            params: &params,
            bytes: 30 + attempt.len() as u64,
        },
        Request::Simple("COMMIT"),
    ];
    let mut transaction = None;
    let outcome = session.flight(state, &requests, None, None, |replies, trusted| {
        transaction = ended(&replies);
        let (released, unknown) = decide(session, 0, expected, replies, trusted, false);
        let outcome = if unknown {
            Err(BackendError::Unknown)
        } else {
            match released.answer {
                Ok(()) => Ok(()),
                Err(HistoryError::Busy) => Err(BackendError::Busy),
                Err(HistoryError::UnknownOutcome) => Err(BackendError::Unknown),
                // Any other definite refusal (stale, missing, etc.): answered.
                Err(_) => Ok(()),
            }
        };
        (outcome, unknown)
    });
    if let Some(committed) = transaction {
        count_transaction(state, committed);
    }
    outcome?
}

/// The row's release alone, on a client that holds none of the op's keys
/// (`Session::release_lost`): the same fenced delete, each step answered
/// before the next.
pub(crate) fn alone(
    session: &Session,
    op_id: [u8; 16],
) -> Result<impl FnOnce(&mut postgres::Client) -> Result<(), BackendError>, BackendError> {
    let delete = delete_sql(session.settings.schema.as_str())?;
    let expected = i64::try_from(session.incarnation.load(Ordering::SeqCst))
        .map_err(|_| BackendError::Integrity)?;
    let attempt = nonce();
    let begin = begin_sql(session, &attempt);
    Ok(move |client: &mut postgres::Client| {
        let mut run = || -> Result<i64, postgres::Error> {
            client.batch_execute(&begin)?;
            let params: [&(dyn ToSql + Sync); 4] = [&op_id.as_slice(), &expected, &"", &attempt];
            let row = client.query_one(&delete, &params)?;
            client.batch_execute("COMMIT")?;
            row.try_get(0)
        };
        match run().map_err(|error| rows::error(&error))? {
            generation if expected != 0 && generation != expected => Err(BackendError::Stale),
            _ => Ok(()),
        }
    })
}

/// An op whose release could not be sent on a quarantined writer: its keys
/// went with the connection, and its row is left for the next reopen.
fn orphaned(session: &Session, op_id: &[u8; 16]) {
    if session.take_op(op_id).is_some() {
        session.note_orphan(*op_id);
    }
}

/// A refusal that is definite: a SQLSTATE with a definite rule, or a
/// request the client never sent on a session still trusted.
fn definite(refusal: &Refusal, trusted: bool) -> Option<BackendError> {
    match refusal.code.as_ref() {
        Some(code) => Some(rows::sqlstate(code.code())).filter(|e| *e != BackendError::Unknown),
        None => (!refusal.sent && trusted && refusal.error != BackendError::Unknown)
            .then_some(refusal.error),
    }
}

/// The release's outcome and whether it is unknown (the session is then
/// quarantined).
fn decide(
    session: &Session,
    keys: usize,
    expected: i64,
    replies: Vec<Result<Reply, Refusal>>,
    trusted: bool,
    registered: bool,
) -> (Released, bool) {
    let mut replies = replies.into_iter();
    let begin_reply = replies.next();
    let delete_reply = replies.next();
    let commit_reply = replies.next();
    let unlock_reply = if keys > 0 { replies.next() } else { None };

    let unknown = || {
        (
            Released {
                answer: Err(BackendError::Unknown.into()),
                kept: false,
            },
            true,
        )
    };

    // 1. BEGIN batch (settings + lock_timeout + attempt token).
    let begin_refusal = match begin_reply {
        Some(Ok(_)) => None,
        Some(Err(refusal)) => match definite(&refusal, trusted) {
            Some(error) if trusted => Some(error),
            _ => return unknown(),
        },
        None => return unknown(),
    };

    // 2. Determine delete + commit answer.
    let answer = if let Some(error) = begin_refusal {
        // BEGIN failed before attempt was set: delete was a no-op and commit
        // saw no open transaction. Only stay unquarantined if trusted.
        if !trusted {
            return unknown();
        }
        Err(HistoryError::from(error))
    } else {
        let delete_answer = match delete_reply {
            Some(Ok(Reply::Rows(found))) => match found.first().and_then(|row| {
                let generation = row.try_get::<_, i64>(0).ok()?;
                let attempted = row.try_get::<_, bool>(3).ok()?;
                let missing = registered && row.try_get::<_, i64>(1).ok()? == 0;
                Some((generation, attempted, missing))
            }) {
                Some((_, false, _)) => return unknown(),
                Some((generation, true, _)) if expected != 0 && generation != expected => {
                    Err(HistoryError::StaleStore)
                }
                Some((_, true, true)) if keys > 0 => Err(HistoryError::Conflict("holder changed")),
                Some((_, true, _)) => Ok(()),
                None => return unknown(),
            },
            Some(Err(refusal)) => match definite(&refusal, trusted) {
                Some(error) => Err(error.into()),
                None => return unknown(),
            },
            _ => return unknown(),
        };
        match (delete_answer, commit_reply) {
            (Ok(()), Some(Ok(_))) => Ok(()),
            (Ok(()), Some(Err(refusal))) => match definite(&refusal, trusted) {
                Some(error) => Err(error.into()),
                None => return unknown(),
            },
            (Ok(()), None) => return unknown(),
            (Err(err), Some(Ok(_))) => Err(err),
            (Err(err), Some(Err(refusal))) if !refusal.sent && trusted => Err(err),
            (Err(_), _) => return unknown(),
        }
    };
    // 3. Some(kept), or None when what the session holds is unknown; `pooled`
    // flags an unlock on another backend, or a successful DELETE whose
    // `layerfs.released` token the unlock did not find (#813). On the
    // session's own backend a `released = false` key was not held, so
    // nothing of it is held either way: only the backend decides.
    let (kept, pooled) = match (keys, unlock_reply) {
        (0, _) => (Some(false), false),
        (_, Some(Ok(Reply::Rows(found)))) if found.is_empty() && answer.is_err() => {
            (Some(true), false)
        }
        (_, Some(Ok(Reply::Rows(found)))) if found.is_empty() => (None, true),
        (_, Some(Ok(Reply::Rows(found)))) if found.len() == keys => {
            let pids: Option<Vec<i64>> = (found.iter())
                .map(|row| row.try_get::<_, i64>(1).ok())
                .collect();
            match pids {
                Some(pids) if pids.iter().all(|pid| session.note_backend(*pid)) => {
                    (Some(false), false)
                }
                Some(_) => (None, true),
                None => (None, false),
            }
        }
        (_, Some(Err(refusal))) if !refusal.sent && trusted => (Some(true), false),
        _ => (None, false),
    };
    // A pooled route is refused whatever the delete answered. The quarantine
    // closes this client's connection, but behind a transaction pooler that
    // does not end the server backend: keys this session took there stay
    // held until the pooler recycles that backend.
    if pooled {
        return (
            Released {
                answer: Err(HistoryError::Unsupported(TRANSACTION_POOLED)),
                kept: false,
            },
            true,
        );
    }
    match kept {
        Some(kept) => (Released { answer, kept }, false),
        // The delete's answer stands; the closed connection gives back
        // every key, so none is kept.
        None => (
            Released {
                answer,
                kept: false,
            },
            true,
        ),
    }
}
