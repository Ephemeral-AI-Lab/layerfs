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
use crate::backend::seam::Record;

/// A refused owner release may be retried only for the row observed when
/// queuing it. Compare raw placement, state and update time as well as ID.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct SqliteRelease {
    op: [u8; 16],
    row: Record,
}

impl SqliteRelease {
    fn read(tx: &Transaction<'_>, op: [u8; 16]) -> HistoryResult<Option<Self>> {
        Ok(tx
            .query("gc_intent_adopt_locked", params![op.to_vec()])?
            .pop()
            .map(|row| Self { op, row }))
    }

    pub(crate) fn release_if_unchanged(&self, tx: &Transaction<'_>) -> HistoryResult<()> {
        if Self::read(tx, self.op)?.as_ref() == Some(self) {
            release_in(tx, &self.op)?;
        }
        Ok(())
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
/// On SQLite a release refused `Busy` ran nothing. Its row, which its owner
/// has given up, is deleted by the next ordinary write only if unchanged;
/// a handle closed before one leaves the row to its owner's process end. The
/// refusal is still the answer, and a release whose outcome is unknown is
/// never such an orphan. A release PostgreSQL refuses keeps its row and keys.
pub(crate) fn release(provider: &HistoryProvider, op_id: &[u8; 16]) -> HistoryResult<()> {
    match &provider.engine {
        Engine::Sqlite(_) => provider
            .write(|tx| release_in(tx, op_id))
            .inspect_err(|error| {
                if matches!(error, HistoryError::Busy) {
                    // Owner release addresses the ID. Freeze its target before
                    // returning Busy. If the row cannot be read, leave it for
                    // normal dead-owner recovery rather than queue a bare ID.
                    if let Ok(Some(owner)) = provider.read(|tx| SqliteRelease::read(tx, *op_id)) {
                        provider.orphans().push(owner);
                    }
                }
            }),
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

/// Operator repair never runs the owner's unlock or orphan path. The SQLite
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
    provider.write_repair(|tx| {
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
        Ok(true)
    })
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
