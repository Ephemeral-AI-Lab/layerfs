//! PostgreSQL session-scoped advisory keys: the shared/exclusive keys a
//! mount or removal keeps across its statements, taken and given back in one
//! statement each; the owner's release; and the refusal a
//! transaction-pooled connection gets.

use super::intents::*;
use crate::backend::error::BackendError;
use crate::backend::postgresql::history::statements;
use crate::backend::postgresql::session::connection::{Session, SessionKey};
use crate::backend::postgresql::session::transaction::{Mode, Transaction as Statements};
use std::{
    cell::Cell,
    sync::{atomic::Ordering, Arc},
};

const LOCK_SESSION: &str = "gc_lock_session";
const UNLOCK_SESSION: &str = "gc_unlock_session";

/// One `Mode::Bare` statement's text, with the Store's schema named.
fn bare(tx: &Statements<'_>, key: &str) -> Result<String, BackendError> {
    statements::bare(key)
        .map(|sql| sql.replace("{s}", tx.schema))
        .ok_or(BackendError::Integrity)
}

/// The generation the session's statements must still see: `0` before its
/// open set one, which leaves them unfenced as every other statement is.
fn expected(session: &Session) -> Result<i64, BackendError> {
    i64::try_from(session.incarnation.load(Ordering::SeqCst)).map_err(|_| BackendError::Integrity)
}

/// One row of the lock statement: whether its key was granted (`None`: not
/// tried), the backend that ran it and the Store's generation.
struct Granted {
    granted: Option<bool>,
    pid: i64,
    generation: i64,
}

/// Takes all of one intent's session keys in one statement and returns them
/// as this session now holds them (spec §5.2: all or none), with the epoch
/// of the connection that holds them: a later turn that relies on them, or
/// gives them back, is pinned to it (`Session::ready_pinned`), so a reopen
/// in between (whose new connection holds none of them) refuses it instead
/// of running it keyless or unlocking another op's level. A stale session
/// takes none and is `StaleStore`; a refused key unlocks exactly the keys the
/// statement granted, then reports the refusal of the first refused key in
/// Store → project → Branch order.
///
/// The statement's reply decides what is held. A reply that cannot be read,
/// or a failed statement (one may fail after granting some keys, and session
/// locks survive the rollback), leaves the held keys unknown: it is
/// `Unknown`, which quarantines the session and closes its connection, so
/// the server gives back every key it holds.
pub(super) fn session_lock(
    session: &Arc<Session>,
    catalog: CatalogId,
    keys: &[(u8, Vec<u8>, bool)],
) -> HistoryResult<(Vec<SessionKey>, u64)> {
    let held: Vec<SessionKey> = (keys.iter())
        .map(|(kind, id, shared)| (advisory_key(catalog, *kind, id), *shared))
        .collect();
    let (ids, modes): (Vec<i64>, Vec<bool>) = held.iter().copied().unzip();
    let expected = expected(session)?;
    let epoch = Cell::new(0);
    let rows = session.run_turn(
        Mode::Bare,
        None,
        |tx| -> Result<Vec<Granted>, BackendError> {
            epoch.set(tx.epoch());
            let expected_pid = session.backend_pid.load(Ordering::SeqCst);
            let sql = bare(tx, LOCK_SESSION)?;
            let bytes = 9 * ids.len() as u64 + 16;
            let found = (tx.typed(&sql, &[&ids, &modes, &expected, &expected_pid], bytes))
                .map_err(|_| BackendError::Unknown)?;
            if found.is_empty() {
                // No generation row: the statement tried no key.
                return Err(BackendError::Integrity);
            }
            let mut rows: Vec<Option<Granted>> = (0..ids.len()).map(|_| None).collect();
            for row in &found {
                let read = || -> Result<(usize, Granted), postgres::Error> {
                    let ord: i64 = row.try_get(0)?;
                    let granted = Granted {
                        granted: row.try_get(1)?,
                        pid: row.try_get(2)?,
                        generation: row.try_get(3)?,
                    };
                    Ok((usize::try_from(ord).unwrap_or(0), granted))
                };
                let (ord, granted) = read().map_err(|_| BackendError::Unknown)?;
                let slot = (ord.checked_sub(1))
                    .and_then(|index| rows.get_mut(index))
                    .ok_or(BackendError::Unknown)?;
                *slot = Some(granted);
            }
            let rows = rows
                .into_iter()
                .collect::<Option<Vec<Granted>>>()
                .ok_or(BackendError::Unknown)?;
            // Spec §5.2 item 34 (#776 C1, #813): a session advisory lock only
            // means presence if the same backend keeps it. The SQL guards on
            // `expected_pid` so no key was acquired on a foreign backend; any
            // mismatch quarantines the session and refuses `Unsupported`.
            if rows.iter().any(|row| !session.note_backend(row.pid)) {
                return Err(BackendError::TransactionPooled);
            }
            Ok(rows)
        },
        |state, result| {
            if matches!(result, Err(BackendError::TransactionPooled)) {
                state.quarantine();
            }
        },
    )?;
    let granted: Vec<SessionKey> = (held.iter().zip(&rows))
        .filter(|(_, row)| row.granted == Some(true))
        .map(|(key, _)| *key)
        .collect();
    if rows
        .iter()
        .any(|row| expected != 0 && row.generation != expected)
    {
        // The statement tries no key on a moved Store, so none was taken
        // and then answered `Stale` (#776 P2); any reported granted anyway
        // is given back.
        let _ = session_unlock(session, &granted, Some(epoch.get()));
        return Err(HistoryError::StaleStore);
    }
    if let Some(index) = rows.iter().position(|row| row.granted != Some(true)) {
        let _ = session_unlock(session, &granted, Some(epoch.get()));
        let (kind, id, shared) = &keys[index];
        return Err(session_lock_refusal(
            session,
            *kind,
            id,
            held[index].0,
            *shared,
        )?);
    }
    Ok((held, epoch.get()))
}

/// The refusal a failed session key reports: the intents at its scope, or the
/// backend the server names; never a holderless `MountsActive`/`Busy` when a
/// holder is available.
fn session_lock_refusal(
    session: &Arc<Session>,
    kind: u8,
    id: &[u8],
    key: i64,
    shared: bool,
) -> HistoryResult<HistoryError> {
    // A read transaction, not `Mode::Statement`: the intent queries are the
    // search-path ones the write path uses.
    let mut found = session.run(false, |statements| {
        scope_intents(&Transaction::new(statements), kind, id)
    })?;
    if shared {
        // A shared key is refused only by an exclusive holder (a compaction
        // or a removal); mounts never exclude mounts, so peer mount rows are
        // not the holder and are not reported as one (#776 G4).
        found.retain(|intent| intent.kind != GcIntentKind::Mount);
    }
    if !found.is_empty() {
        return Ok(classify(&found));
    }
    let scope = match kind {
        2 => GcScopeKind::Project,
        3 => GcScopeKind::Branch,
        _ => GcScopeKind::Store,
    };
    let mut conflict = OpConflict::new(
        if kind == 1 {
            GcIntentKind::Compaction
        } else {
            GcIntentKind::Removal
        },
        scope,
        if kind == 1 {
            "store".to_owned()
        } else {
            hex(id)
        },
        None,
        String::new(),
        false,
    );
    if let Some((pid, client_addr, backend_start)) = session.run(false, |statements| {
        advisory_holder(&Transaction::new(statements), key)
    })? {
        conflict = conflict.with_backend(Some(pid), client_addr, backend_start);
    }
    Ok(HistoryError::BusyOp(Box::new(conflict)))
}
/// Gives back one level of each of `keys` in one statement, which attempts
/// every key: one not held does not stop the ones after it. It runs whatever
/// the Store's generation: keys are only given back. A failed statement may
/// have given back some keys and not others: it is `Unknown`, which
/// quarantines the session and closes its connection, so the server gives
/// back every key it holds. Pinned to the epoch the keys were taken at
/// (`pin`), it sends nothing once that connection has closed: the server
/// gave them back with it, and the current connection holds other ops'
/// levels of the same keys.
pub(super) fn session_unlock(
    session: &Arc<Session>,
    keys: &[SessionKey],
    pin: Option<u64>,
) -> HistoryResult<()> {
    if keys.is_empty() {
        return Ok(());
    }
    let sent = Cell::new(false);
    let gone = Cell::new(false);
    let unlocked = session.run_turn(
        Mode::Bare,
        pin,
        |tx| {
            sent.set(true);
            unlock_rows(session, tx, keys)
        },
        // Only the pin's own refusal counts as unlocked: the connection the
        // keys were taken on has closed, and the server gave them back with
        // it. Any other refusal before the body (a closed session, same
        // thread re-entry, a poisoned lock) is answered as it is.
        |state, result| {
            if matches!(result, Err(BackendError::TransactionPooled)) {
                state.quarantine();
            }
            gone.set(
                !sent.get() && pin.is_some_and(|pin| state.quarantined || state.closed != pin),
            );
        },
    );
    match unlocked {
        Err(_) if gone.get() => Ok(()),
        other => Ok(other?),
    }
}

/// Takes `op` from the ops this session holds and gives back its keys, in
/// one writer turn: a reopen takes the keys of every held op again, so
/// taking the op and unlocking its keys never straddle one. A turn refused
/// on a quarantined session takes the op too: its keys went with the
/// connection and must not be taken again.
pub(super) fn session_unlock_op(session: &Arc<Session>, op: &[u8; 16]) -> HistoryResult<()> {
    session.run_turn(
        Mode::Bare,
        None,
        |tx| match session.take_op(op) {
            Some(keys) if !keys.is_empty() => unlock_rows(session, tx, &keys),
            _ => Ok(()),
        },
        |state, result| {
            if matches!(result, Err(BackendError::TransactionPooled)) {
                state.quarantine();
            }
            if result.is_err() && state.quarantined {
                let _ = session.take_op(op);
            }
        },
    )?;
    Ok(())
}

/// The unlock statement for `keys` on this turn: every key must have run on
/// this session's own backend, else [`BackendError::TransactionPooled`]
/// (#813; the statement's guard then gave nothing back). On the session's own
/// backend a `released = false` key was not held, so nothing of it is held
/// either way: that is not a pooler and not an error.
fn unlock_rows(
    session: &Session,
    tx: &Statements<'_>,
    keys: &[SessionKey],
) -> Result<(), BackendError> {
    let (ids, modes): (Vec<i64>, Vec<bool>) = keys.iter().copied().unzip();
    let expected_pid = session.backend_pid.load(Ordering::SeqCst);
    let sql = bare(tx, UNLOCK_SESSION)?;
    let bytes = 9 * ids.len() as u64 + 8;
    let found = (tx.typed(&sql, &[&ids, &modes, &expected_pid], bytes))
        .map_err(|_| BackendError::Unknown)?;
    if found.len() != keys.len() {
        return Err(BackendError::Unknown);
    }
    for row in &found {
        let _released: bool = row.try_get(0).map_err(|_| BackendError::Integrity)?;
        let pid: i64 = row.try_get(1).map_err(|_| BackendError::Integrity)?;
        if !session.note_backend(pid) {
            return Err(BackendError::TransactionPooled);
        }
    }
    Ok(())
}
