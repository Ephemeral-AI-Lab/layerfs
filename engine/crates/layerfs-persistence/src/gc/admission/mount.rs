//! A Workspace mount's registration on PostgreSQL as one pipelined message
//! (#768 step B, `backend/postgresql/history/mount.rs`): the session keys,
//! the Branch probe, the conflict scan, the intent insert, the `COMMIT` and
//! the bound node's markers, one round trip.
//!
//! The message admits only what the statement-by-statement registration
//! would admit with nothing to settle: it refuses whenever a live operation
//! row conflicts, dead or not. Every definite refusal it does not report
//! itself (`StaleStore` and a pooled connection, which that registration
//! would report too, and a lock timeout before any key, reported `Busy`
//! because that registration's key statement would wait without one) is
//! decided by that registration, once,
//! whatever its cause: a refusal after the keys were
//! granted first gives back exactly those keys (one statement), and a
//! refused key leaves none held. That registration then settles provably
//! dead rows and reports `MountsActive`, `Busy` or `Unresolved` with the
//! holder, or registers. A stale generation and a transaction-pooled
//! connection are reported as they are; an unknown outcome quarantines the
//! session and is never sent again.
use super::intents::*;
use crate::backend::postgresql::history::mount::{admit, Admission, IntentRow};
use crate::backend::postgresql::session::connection::SessionKey;
use layerfs_history::identity::NodeId;
use layerfs_history::MountMarkers;

/// Registers `intent` and, with `markers` (`(stack, node)`), reads the
/// node's removals after it committed. On PostgreSQL a Branch mount on a
/// session with a generation is one message; anything else, and every
/// refusal of that message it cannot report exactly, registers statement by
/// statement and reads nothing.
///
/// A mount whose outcome is unknown may have committed its row, and never
/// reached its caller, which so holds no op to release: a writer that
/// reopens records the op, inside the turn that lost the reply, and
/// releases it when it reopens (`Session::note_orphan`).
pub(crate) fn register_mount(
    provider: &HistoryProvider,
    intent: &GcIntent,
    markers: Option<(LayerStackId, NodeId)>,
) -> HistoryResult<MountMarkers> {
    match one_message(provider, intent, markers) {
        Ok(Some(read)) => Ok(read),
        Ok(None) => register_separately(provider, intent).map(|()| MountMarkers::NotRead),
        Err(error) => Err(error),
    }
}

/// The one-message registration alone: `Some` when it admitted (the keys
/// held with the op), `None` when it does not apply or met any definite
/// refusal, with nothing written and no key held (keys it held are given
/// back first), for [`register_separately`] to decide once; `Err` only for
/// `StaleStore`, a pooled connection (the answers that registration would
/// give itself), `Busy` for a lock timeout before any key was taken (that
/// registration's key statement has no lock timeout), a refusal on a
/// session that lost a reply, and an unknown
/// outcome, which quarantined the session and is never sent again.
pub(crate) fn one_message(
    provider: &HistoryProvider,
    intent: &GcIntent,
    markers: Option<(LayerStackId, NodeId)>,
) -> HistoryResult<Option<MountMarkers>> {
    require_live(intent)?;
    let session = match &provider.engine {
        Engine::Postgres(session)
            if intent.kind == GcIntentKind::Mount
                && intent.scope_kind == GcScopeKind::Branch
                && intent.project_id.is_some()
                && session
                    .incarnation
                    .load(std::sync::atomic::Ordering::SeqCst)
                    != 0 =>
        {
            session.mount_session()?
        }
        _ => return Ok(None),
    };
    let session = &session;
    let catalog = provider.catalog_id;
    let keys: Vec<SessionKey> = (advisory_keys(catalog, intent).iter())
        .map(|(kind, id, shared)| (advisory_key(catalog, *kind, id), *shared))
        .collect();
    let row = IntentRow {
        op_id: intent.op_id.to_vec(),
        project_id: intent.project_id.clone().unwrap_or_default(),
        branch_id: intent.scope_id.clone(),
        kind: intent.kind.as_str(),
        scope_kind: intent.scope_kind.as_str(),
        workspace: intent.workspace.map(|bytes| hex(&bytes)),
        sandbox: intent.sandbox.clone(),
        machine: intent.machine.clone(),
        project: intent.project.clone(),
        branch: intent.branch.clone(),
        owner_runtime: intent.owner_runtime.clone(),
        owner_boot: intent.owner_boot.clone(),
        phase: intent.phase.clone(),
        evidence: place_evidence(intent),
        updated_ms: now_ms(),
        generation: intent.generation,
    };
    let asked = markers.map(|(stack, node)| (node.as_slice().to_vec(), stack.as_slice().to_vec()));
    let asked = asked
        .as_ref()
        .map(|(node, stack)| (node.as_slice(), stack.as_slice()));
    // Inside the admission's turn: an admitted op is held (its keys are on
    // that connection), and an unknown one recorded as an orphan, before
    // any reopen can read them.
    let mut earlier = None;
    let settle = |admission: &Admission| match admission {
        Admission::Admitted(_) => earlier = session.hold_op(intent.op_id, keys.clone()),
        Admission::Unknown => session.note_orphan(intent.op_id),
        _ => {}
    };
    let (admission, epoch) = match admit(session, &keys, &row, asked, settle) {
        Ok(admitted) => admitted,
        // An unknown outcome quarantined the session: never sent again.
        Err(BackendError::Unknown) => return Err(BackendError::Unknown.into()),
        // A definite refusal before anything was sent (a statement that did
        // not prepare, among others): nothing written, no key held.
        Err(_) => return Ok(None),
    };
    match admission {
        Admission::Admitted(found) => {
            // A second registration of a held op keeps one level per key.
            if let Some(earlier) = earlier {
                let _ = session_unlock(session, &earlier, Some(epoch));
            }
            Ok(Some(match found.map(paths::node_markers_of) {
                Some(Ok(found)) => MountMarkers::Read(found),
                _ => MountMarkers::NotRead,
            }))
        }
        Admission::Holding => {
            session_unlock(session, &keys, Some(epoch))?;
            Ok(None)
        }
        Admission::Released => Ok(None),
        Admission::Refused(error) => Err(error),
        Admission::Unknown => Err(BackendError::Unknown.into()),
    }
}

/// Whether the statement-by-statement registration's own checks refuse
/// `intent` before it settles anything: its Branch is missing or retired,
/// or a live operation conflicts in its scope (`validate_scope`,
/// `conflicts_for`), read in one transaction.
pub(crate) fn separately_refuses(
    provider: &HistoryProvider,
    intent: &GcIntent,
) -> HistoryResult<bool> {
    provider.read(|tx| {
        if validate_scope(tx, intent).is_err() {
            return Ok(true);
        }
        Ok(!conflicts_for(tx, intent)?.is_empty())
    })
}

const MOUNT_INSERT: &str = "gc_intent_mount_insert";

/// Returns the dedicated mount admission peer for a PostgreSQL `Mount` intent
/// (`None` for non-mount intents that stay on the publication lane writer).
pub(super) fn mount_peer_for(
    session: &crate::backend::postgresql::session::connection::Session,
    intent: &GcIntent,
) -> HistoryResult<Option<std::sync::Arc<crate::backend::postgresql::session::connection::Session>>>
{
    if intent.kind == GcIntentKind::Mount {
        Ok(Some(session.mount_session()?))
    } else {
        Ok(None)
    }
}

/// SQLite binds the session stamp after all shared fields. SQLite's named
/// parameters are positional in order of first occurrence.
pub(super) fn registration_values(intent: &GcIntent, stamp: Option<&str>) -> Vec<Param> {
    params![
        intent.op_id.to_vec(),
        intent.kind.as_str(),
        intent.scope_kind.as_str(),
        intent.scope_id.clone(),
        intent.workspace.map(|bytes| hex(&bytes)),
        intent.sandbox.clone(),
        intent.machine.clone(),
        intent.project.clone(),
        intent.branch.clone(),
        intent.owner_runtime.clone(),
        intent.owner_boot.clone(),
        "live",
        // The SQL is shared. Only raw SQLite registrations have a stamp
        // with generation zero. PostgreSQL must bind its original bigint.
        if stamp.is_some() && intent.generation == 0 {
            Param::OptionalText(None)
        } else {
            Param::I64(intent.generation)
        },
        intent.phase.clone(),
        place_evidence(intent),
        now_ms(),
        stamp.map(str::to_owned),
    ]
}

/// SQLite clean-mount fast path (#862): combines the Branch check, the
/// scope-conflict scan and the insert into one statement (3 statements / 1 tx
/// instead of 5 / 1). The Branch check also carries #814 fix A's rule (a live
/// `layer_stack` row, a stack not retired), so the fast path admits exactly
/// what `validate_scope` admits. Returns `Ok(false)` whenever the Branch is
/// missing or retired, its stack row is gone, any live operation conflicts,
/// or `op_id` already exists, so `register_in` falls through inside the same
/// `BEGIN IMMEDIATE` transaction.
pub(super) fn try_sqlite_mount_insert(
    tx: &Transaction<'_>,
    intent: &GcIntent,
    stamp: Option<&str>,
) -> HistoryResult<bool> {
    if intent.kind != GcIntentKind::Mount
        || intent.scope_kind != GcScopeKind::Branch
        || BranchId::from_slice(&intent.scope_id).is_err()
    {
        return Ok(false);
    }
    let Some(project_id) = &intent.project_id else {
        return Ok(false);
    };
    let mut values = registration_values(intent, stamp);
    values.push(Param::Bytes(project_id.clone()));
    let written = tx.execute(MOUNT_INSERT, values)?;
    Ok(written > 0)
}

/// Registers one shared (`mount`, `init`, `merge`) or exclusive
/// (`compaction`) intent. A PostgreSQL Branch mount is one message
/// ([`register_mount`]); everything else, and every refusal that message
/// cannot report exactly, registers as [`register_separately`] does.
pub(crate) fn register(provider: &HistoryProvider, intent: &GcIntent) -> HistoryResult<()> {
    register_mount(provider, intent, None).map(drop)
}

/// Registers one intent statement by statement.
///
/// On PostgreSQL the intent's advisory keys are taken first, in one
/// statement, and kept with the op so its release needs no read. A mount's
/// registration then writes outside the publication lane (#768,
/// `Mode::Admit`): it writes only its `gc_intent` row, which no publication
/// reads, and every registration it must see (a removal, a compaction, a
/// path-removal marker) takes a key that conflicts with the mount's before
/// it scans, so under READ COMMITTED the mount's scan, which follows its own
/// key grant, sees every such row that committed; mounts never refuse each
/// other, and a merge or publish never refuses a mount (its row is not in the
/// mount's scan: neither excludes the other). Init and merge take only shared keys and refuse each other by their
/// rows alone, so off the lane two of them could both register: they stay on
/// the lane, and so do the rare compaction and removal registrations.
pub(crate) fn register_separately(
    provider: &HistoryProvider,
    intent: &GcIntent,
) -> HistoryResult<()> {
    match &provider.engine {
        Engine::Sqlite(session) => {
            let mut admit_ran = false;
            use crate::backend::postgresql::session::attempt;
            let mut held = None;
            let mut first = None;
            let token = match intent.generation {
                0 if intent.kind.shared() => attempt::generation(),
                generation => generation,
            };
            let result = provider.write(|tx| {
                let owners = session.owners.admit(tx)?;
                let stamp = intent.kind.shared().then(|| {
                    let nonce = owners
                        .session
                        .as_ref()
                        .unwrap_or_else(|| first.get_or_insert_with(attempt::nonce));
                    if intent.generation == 0 {
                        format!("{nonce}:r{token}")
                    } else {
                        format!("{nonce}:{token}")
                    }
                });
                held = Some(owners);
                register_in(tx, intent, provider, &mut admit_ran, stamp.as_deref())
            });
            if let Some(mut held) = held {
                if result.is_ok() {
                    held.dirty = false;
                    if let Some(nonce) = first {
                        held.session = Some(nonce);
                    }
                    if intent.kind.shared() {
                        held.active.insert(intent.op_id, token);
                    } else {
                        held.active.remove(&intent.op_id);
                    }
                }
            }
            if result.is_err() && admit_ran {
                let (key, params) = conflict_pair(intent);
                super::sweep::sweep(provider, intent, key, params, true);
            }
            result
        }
        Engine::Postgres(session) => {
            let owned = mount_peer_for(session, intent)?;
            let session = owned.as_ref().unwrap_or(session);
            let (keys, epoch) = session_lock(
                session,
                provider.catalog_id,
                &advisory_keys(provider.catalog_id, intent),
                intent.branch.as_deref(),
            )?;
            let mode = match intent.kind {
                GcIntentKind::Mount => Mode::Admit,
                _ => Mode::Write,
            };
            // Pinned to the connection that holds the keys: after a reopen
            // they are gone, and the row is not written keyless. The op is
            // held, or a mount whose outcome is unknown recorded as an
            // orphan, before the turn ends, so no reopen comes in between.
            let mut earlier = None;
            let mut admit_ran = false;
            let result = session.run_turn(
                mode,
                Some(epoch),
                |statements| {
                    register_in(
                        &Transaction::new(statements),
                        intent,
                        provider,
                        &mut admit_ran,
                        None,
                    )
                },
                |state, result| match result {
                    Ok(()) => earlier = session.hold_op(intent.op_id, keys.clone()),
                    Err(_) if state.quarantined && intent.kind == GcIntentKind::Mount => {
                        session.note_orphan(intent.op_id)
                    }
                    Err(_) => {}
                },
            );
            // The failure-path sweep runs before the keys are released and
            // never on a `validate_scope` refusal (fix A).  Its own
            // transaction is `Mode::Admit`, so it adds no lane wait.
            if result.is_err() && admit_ran {
                let (key, params) = conflict_pair(intent);
                super::sweep::sweep(provider, intent, key, params, true);
            }
            match &result {
                // A second registration of a held op keeps one level per key.
                Ok(()) => {
                    if let Some(earlier) = earlier {
                        let _ = session_unlock(session, &earlier, Some(epoch));
                    }
                }
                Err(_) => {
                    let _ = session_unlock(session, &keys, Some(epoch));
                }
            }
            result
        }
    }
}

impl crate::PostgresHandles {
    /// One Store-wide snapshot of outstanding mounts in operation order.
    /// The doctor asks for one more than it can judge to detect overflow.
    pub fn mount_intents(&self, limit: u32) -> HistoryResult<Vec<GcIntent>> {
        self.history
            .read(|tx| query(tx, "gc_mount_preview", params![i64::from(limit)]))
    }
}
