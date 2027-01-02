//! Owner release and the ordered worker-start reconcile.
//!
//! The Store keeps no machine-authority row: a worker start records its
//! ordered incarnation in the home `MachineRecord`, and the reconcile here
//! compares the intents recorded at that machine with the new value. A
//! recorded incarnation older than the new one is a previous worker's
//! placement and is settled; one that is equal is current, and one that is
//! newer can only come from a restore, so it stays uncertain, never dead.
use super::intents::*;
use crate::backend::postgresql::history::release::release as released;
use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};

/// Only currently held shared operations. A Busy release forgets its generation
/// immediately. No failed release, row copy or retry is stored here.
#[derive(Default)]
pub(crate) struct Owners {
    held: Mutex<Held>,
}

#[derive(Default)]
pub(crate) struct Held {
    pub(super) session: Option<String>,
    pub(super) active: BTreeMap<[u8; 16], i64>,
    pub(super) dirty: bool,
    next_probe: usize,
}

impl Owners {
    fn held(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn forget(&self, op: &[u8; 16], generation: i64, busy: bool) {
        let mut held = self.held();
        if held.active.get(op) == Some(&generation) {
            held.active.remove(op);
            held.next_probe = held.next_probe.min(held.active.len() * 2);
            held.dirty |= busy;
        }
    }

    /// Under BEGIN IMMEDIATE, retire only this handle's inactive writers.
    /// Registration keeps the guard through commit, so a rollback or a Busy
    /// close racing the commit cannot lose the need for another scan.
    pub(crate) fn admit(&self, tx: &Transaction<'_>) -> HistoryResult<MutexGuard<'_, Held>> {
        let mut held = self.held();
        // A peer or dead-owner sweep can end registrations without a local
        // close. Check at geometric growth boundaries before changing any row.
        // Missing IDs can be forgotten even if this admission rolls back.
        let count = held.active.len();
        let prune = count >= held.next_probe.max(64);
        if prune || held.dirty {
            let ids: Vec<u8> = held.active.keys().flatten().copied().collect();
            let args = params![ids, held.session.clone()];
            if prune {
                for row in tx.query("gc_intent_disowned", args.clone())? {
                    held.active.remove(cell::<Vec<u8>>(&row, 0)?.as_slice());
                }
                held.next_probe = held.active.len() * 2;
            }
            if held.dirty {
                tx.execute("gc_intent_release_inactive", args)?;
            }
        }
        Ok(held)
    }
}

/// Deletes one intent, and on PostgreSQL releases the session keys it held.
///
/// On PostgreSQL the keys are the ones this session took when it registered
/// the op, kept with it, whatever the row's state or whether it still
/// exists. An operator cannot unlock another session's keys. Historical
/// done rows remain untouched by owner release.
/// Only an op this session registered and still holds is unlocked, once: a
/// repeated release, or one of a row another session registered, unlocks
/// nothing, so no key level a live mount of this session holds is dropped.
///
/// The delete is one fenced autocommit statement outside the publication
/// lane (#768), and runs strictly before the unlock: until the row is gone
/// the keys still exclude a removal or compaction. A failed delete unlocks
/// nothing and keeps the op held, so a later release still can. Since #768
/// step C both go in one pipelined message, one round trip
/// (`backend/postgresql/history/release.rs`): the unlock gives the keys back
/// only when no live row of the op remains at the session's generation.
///
/// A SQLite Busy refusal ends local ownership. An unknown outcome does not.
pub(crate) fn release(provider: &HistoryProvider, op_id: &[u8; 16]) -> HistoryResult<()> {
    match &provider.engine {
        Engine::Sqlite(session) => {
            let owners = &session.owners;
            let generation = owners.held().active.get(op_id).copied();
            let result = provider.write(|tx| {
                if generation.is_none() && owners.held().active.contains_key(op_id) {
                    // A new writer on this handle registered while close waited.
                    return Ok(());
                }
                let stamp = owners.held().session.clone();
                tx.execute(
                    "gc_intent_release_owner",
                    params![op_id.to_vec(), generation.unwrap_or_default(), stamp],
                )?;
                Ok(())
            });
            if let (Some(generation), Ok(()) | Err(HistoryError::Busy)) = (generation, &result) {
                owners.forget(op_id, generation, result.is_err());
            }
            result
        }
        // The op's keys are taken, and kept or dropped, inside the
        // release's own turn (`release.rs`). Mount ops live on the dedicated
        // admission peer (#862 Option C); non-mount ops live on `session`.
        Engine::Postgres(session) => {
            if session.holds_op(op_id) {
                released(session, op_id)?.answer
            } else if let Some(peer) = session.mount_session_if_open() {
                released(&peer, op_id)?.answer
            } else {
                released(session, op_id)?.answer
            }
        }
    }
}

/// Operator repair never runs the owner's unlock path. The SQLite
/// writer and PostgreSQL publication lane serialize with publishing writes.
/// Mount admission runs off that lane, so take the scope key and lock the
/// current row before comparing it with the evidence the caller observed.
pub(crate) fn drop_holder(
    provider: &HistoryProvider,
    expected: &GcIntent,
    force: bool,
) -> HistoryResult<bool> {
    let scope = match expected.scope_kind {
        GcScopeKind::Project => 2,
        GcScopeKind::Branch => 3,
        GcScopeKind::Store => return Err(HistoryError::Busy),
    };
    if expected.kind == GcIntentKind::Compaction {
        return Err(HistoryError::Busy);
    }
    let mut held = None;
    let dropped = provider.write(|tx| {
        if let Engine::Postgres(session) = &provider.engine {
            // A grant can precede its entry in held_ops. Check the backend's
            // actual keys in the same turn as the exclusive lock attempt.
            let key = advisory_key(provider.catalog_id, scope, &expected.scope_id);
            if session.holds_op(&expected.op_id)
                || tx.query("gc_lock_repair", params![key])?.is_empty()
            {
                return Err(HistoryError::Busy);
            }
        }
        let rows = query(
            tx,
            "gc_intent_adopt_locked",
            params![expected.op_id.to_vec()],
        )?;
        let Some(current) = rows.first() else {
            return Ok(false);
        };
        if current != expected {
            return Err(HistoryError::Conflict("holder changed"));
        }
        let dead = PlaceView::supplied().dead(current, postgres(provider), &OwnerView::now())?;
        if !dead {
            if !force {
                return Err(HistoryError::Conflict("holder is not proven dead"));
            }
            if current.owner_runtime.is_none()
                || current.owner_boot.is_none()
                || (current.kind == GcIntentKind::Mount
                    && layerfs_history::MountHolderView::of(current).legacy())
            {
                return Err(HistoryError::Busy);
            }
        }
        // Owner release is idempotent. Repair reports a deletion only
        // when DELETE RETURNING confirms the row we just locked.
        if tx.execute(RELEASE, [current.op_id.as_slice()])? != 1 {
            return Err(HistoryError::Conflict("holder was not deleted"));
        }
        if let Engine::Sqlite(session) = &provider.engine {
            held = Some(session.owners.held());
        }
        Ok(true)
    })?;
    if let Some(mut held) = held {
        held.active.remove(&expected.op_id);
    }
    Ok(dropped)
}

/// What admission would say of each of `intents` now: the owner evidence,
/// then the place view scoped on this thread, as [`PlaceView::liveness`]
/// judges a conflict. The view is the one a removal or compaction on the
/// scope admits with: the supplied view alone, never a held intent's own
/// recorded place as the current one, so the verdict is the very one that
/// admission gives. The judgment reads nothing from the Store and writes
/// nothing.
pub(crate) fn liveness(
    provider: &HistoryProvider,
    intents: &[GcIntent],
) -> HistoryResult<Vec<Liveness>> {
    let postgres = postgres(provider);
    let owners = OwnerView::now();
    let mut place = PlaceView::supplied();
    (intents.iter())
        .map(|intent| place.liveness(intent, postgres, &owners))
        .collect()
}

/// Settles the intents at `machine` its new ordered incarnation proves dead.
///
/// One write transaction: no other machine's rows are read, and only a dead
/// intent that is not uncertain is released. A recorded incarnation newer
/// than `incarnation` (a home restore) is kept uncertain like an unordered
/// value that differs.
pub(crate) fn reconcile_machine(
    provider: &HistoryProvider,
    machine: &str,
    incarnation: &str,
) -> HistoryResult<GcReconcile> {
    if machine.is_empty() || incarnation.is_empty() {
        return Err(HistoryError::InvalidInput("GC machine authority"));
    }
    let postgres = postgres(provider);
    provider.write(|tx| {
        let found = query(tx, MACHINE_INTENTS, params![machine])?;
        let owners = OwnerView::now();
        let mut place = PlaceView::for_machine(machine, incarnation);
        let mut reconcile = GcReconcile {
            machine: machine.to_owned(),
            incarnation: incarnation.to_owned(),
            ..GcReconcile::default()
        };
        for intent in found {
            match place.liveness(&intent, postgres, &owners)? {
                Liveness::Dead if !intent.uncertain => {
                    release_in(tx, &intent.op_id)?;
                    reconcile.settled.push(intent.op_id);
                }
                liveness => {
                    reconcile.held += 1;
                    if intent.uncertain || liveness == Liveness::Uncertain {
                        reconcile.uncertain += 1;
                    }
                }
            }
        }
        Ok(reconcile)
    })
}
