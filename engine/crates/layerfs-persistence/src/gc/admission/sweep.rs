//! The failed admission's own sweep (#814): a refused `gc_register` or removal
//! still persists the dead-row adoptions its admission made inside the
//! transaction that refused or rolled back.
//!
//! The sweep is not `settle_dead`: it re-reads the admission's conflict set in
//! its own transaction, judges it with the same `place.settleable` predicate
//! and deletes each judged row through [`settle_dead_tuple`], the
//! tuple-conditioned `DELETE ... RETURNING op_id`.  A row that moved between
//! the scan and the delete (a retry, an operator settle, an uncertain mark, or
//! a benign stamp bump) returns zero rows and is kept: **0 released, row
//! left for a later attempt**, never a wrong delete.
//!
//! On PostgreSQL the scan is the `_locked` sibling of the admission's own
//! statement (`FOR UPDATE`, `ORDER BY op_id`, a literal `LIMIT`): the rows it
//! judges are the rows it holds, and the batch loop keeps the lock window
//! bounded.  SQLite's single writer makes the plain scan sufficient there.
//!
//! A publication's fence does not see a label: on PostgreSQL a sweep runs
//! outside the publication lane (`Mode::Admit`), so it takes, without
//! waiting, the keys a publication holds while it runs.  The Store lane key
//! shared ([`try_lane`]) excludes a lane write (`Mode::Write`: a merge, an
//! Init, a removal's marker), and the Branch key exclusive ([`try_branch`])
//! a Commit on that Branch.  A writer in flight refuses the sweep `Busy` and
//! its rows stay for the next attempt; a sweep that got the keys first holds
//! them until its `COMMIT`, so a Commit that starts meanwhile reads its label
//! after the delete.  Nothing here waits for a lane key.  A mount's
//! registration takes the same keys when it adopts a dead row
//! ([`release_adopted_postgresql`]): refused, it is that registration which
//! answers `Busy`, with nothing registered.
//!
//! The sweep runs on the same thread as the admission, in its own short write
//! transaction(s); it never changes the call's answer, and it records the rows
//! it leaves as `gc_debt_rows` with a closed reason.

use super::intents::{intent_row, postgres, OwnerView};
use super::place::PlaceView;
use crate::backend::postgresql::session::{profile, transaction::Mode};
use crate::backend::seam::{Engine, Param, Record};
use crate::gc::metrics::{record_gc_debt, GcDebtReason};
use crate::history::provider::HistoryProvider;
use crate::history::statement::bindings::params;
use crate::history::statement::rows::cell;
use crate::history::statement::transaction::Transaction;
use layerfs_history::error::{HistoryError, HistoryResult};
use layerfs_history::records::{GcIntent, GcIntentKind, GcScopeKind};
use std::cell::RefCell;
use std::collections::HashSet;

/// The fixed batch size of one locking scan.  It is a literal in the generated
/// `_locked` texts too (`tools/generate_gc_intent_scope.py`): the scan keeps
/// the plain text's three binds.
pub(crate) const BATCH: usize = 8;

/// The most candidates one sweep examines before it leaves the rest,
/// reporting `too-many`.
pub(crate) const MAX_CANDIDATES: usize = 32;

/// The statement key of the tuple-conditioned release.
const RELEASE_TUPLE: &str = "gc_intent_release_tuple";

/// Takes the Store lane key shared, without waiting.
const LANE_KEY_SHARED: &str = "gc_lock_xact_key_shared";

/// Takes one Branch's lane key exclusively, without waiting.
const LANE_KEY_EXCLUSIVE: &str = "gc_lock_xact_key_exclusive";

/// One scanned intent row and the two raw cells the plain intent query does
/// not decode for `GcIntent`: the evidence text (column 14) and, on
/// PostgreSQL, `updated_ms` (the appended column 15).
pub(crate) struct SweepRow {
    pub(crate) intent: GcIntent,
    pub(crate) evidence: Option<String>,
    pub(crate) updated_ms: Option<i64>,
}

/// One scanned row with the pair that produced it (the item-5 seam's carrier).
pub(crate) struct Scanned {
    pub(crate) row: SweepRow,
    pub(crate) key: &'static str,
    pub(crate) statement: &'static str,
    pub(crate) params: Vec<Param>,
}

/// What one sweep did: rows released, rows left, and why they were left.
pub(crate) struct SweepOutcome {
    pub(crate) released: usize,
    pub(crate) left: usize,
    pub(crate) reason: Option<GcDebtReason>,
}

/// One applied batch, as the bounded-scan seam records it.
#[derive(Clone)]
pub(crate) struct TraceBatch {
    pub(crate) key: &'static str,
    pub(crate) statement: &'static str,
    pub(crate) params: Vec<Param>,
    pub(crate) examined: usize,
    pub(crate) released: usize,
}

/// What one armed sweep trace observed.
#[derive(Clone, Default)]
pub(crate) struct Trace {
    pub(crate) batches: Vec<TraceBatch>,
    pub(crate) released: usize,
    pub(crate) left: usize,
    pub(crate) reason: Option<&'static str>,
}

thread_local! {
    /// This thread's armed sweep trace, if any.  The sweep runs on the
    /// admission's thread, so a test sees its own call's batches.
    static TRACE: RefCell<Option<Trace>> = const { RefCell::new(None) };
}

/// Arms a sweep trace on this thread, returning (and saving) an outer one.
pub(crate) fn trace_start() -> Option<Trace> {
    TRACE.with_borrow_mut(|trace| trace.replace(Trace::default()))
}

/// Disarms the trace and returns what this thread's sweep recorded.
pub(crate) fn trace_finish(previous: Option<Trace>) -> Trace {
    let trace = TRACE.with_borrow(Clone::clone).unwrap_or_default();
    TRACE.with_borrow_mut(|slot| *slot = previous);
    trace
}

#[derive(Default)]
struct SweepState {
    judged: HashSet<[u8; 16]>,
    examined: usize,
    released: usize,
    row_changed: usize,
    /// Rows a publication in flight kept this sweep from deleting.
    deferred: usize,
    batches: Vec<TraceBatch>,
}

/// The `_locked` sibling of a plain intent-scope key, or `None` when the key
/// is not one of the six admission scans.
pub(crate) fn locked_key(key: &str) -> Option<&'static str> {
    Some(match key {
        "gc_intent_ops_branch" => "gc_intent_ops_branch_locked",
        "gc_intent_ops_project" => "gc_intent_ops_project_locked",
        "gc_intent_ops_store" => "gc_intent_ops_store_locked",
        "gc_intent_all_branch" => "gc_intent_all_branch_locked",
        "gc_intent_all_project" => "gc_intent_all_project_locked",
        "gc_intent_all_store" => "gc_intent_all_store_locked",
        _ => return None,
    })
}

/// The key a sweep actually resolves: the `_locked` sibling on PostgreSQL,
/// the plain key on SQLite (whose single writer needs neither).
pub(crate) fn scan_key(postgres: bool, plain: &'static str) -> HistoryResult<&'static str> {
    if postgres {
        locked_key(plain).ok_or(HistoryError::Integrity("gc sweep scan"))
    } else {
        Ok(plain)
    }
}

/// The exact text a key resolves to on the sweep's backend.
pub(crate) fn statement(postgres: bool, key: &str) -> HistoryResult<&'static str> {
    if postgres {
        crate::backend::postgresql::history::statements::statement(key).map_err(Into::into)
    } else {
        crate::backend::sqlite::history::history(key).map_err(Into::into)
    }
}

/// The schema of `provider`'s Store on PostgreSQL: its lane keys are named by
/// it, and its statements that delete a settled row take them.
pub(super) fn schema(provider: &HistoryProvider) -> Option<&str> {
    match &provider.engine {
        Engine::Postgres(session) => Some(session.settings.schema.as_str()),
        Engine::Sqlite(_) => None,
    }
}

/// Whether the server granted the two-key transaction lock of `statement`:
/// its reply is one row when it did and none when another session holds the
/// key. Nothing waits.
fn try_lock(
    tx: &Transaction<'_>,
    statement: &str,
    (class, key): (i32, i32),
) -> HistoryResult<bool> {
    let rows = tx.query(statement, params![i64::from(class), i64::from(key)])?;
    Ok(rows.len() == 1 && cell::<i64>(&rows[0], 0)? == 1)
}

/// Takes, shared and until the transaction ends, the Store lane key a
/// publication holds while it writes: `false` when a lane write holds it
/// exclusively.
pub(super) fn try_lane(tx: &Transaction<'_>, schema: &str) -> HistoryResult<bool> {
    try_lock(tx, LANE_KEY_SHARED, profile::store_lane_key(schema))
}

/// Takes, exclusively and until the transaction ends, `branch`'s lane key,
/// which a Commit on that Branch holds while it writes: `false` when one
/// does.
pub(super) fn try_branch(tx: &Transaction<'_>, schema: &str, branch: &[u8]) -> HistoryResult<bool> {
    try_lock(tx, LANE_KEY_EXCLUSIVE, profile::branch_key(schema, branch))
}

/// The keys a statement that settles `intent` needs: the Store lane key, and
/// for a label at Branch scope that Branch's key. `false`: a publication
/// holds one, and the row stays.
fn try_keys(tx: &Transaction<'_>, schema: &str, intent: &GcIntent) -> HistoryResult<bool> {
    Ok(try_lane(tx, schema)?
        && (intent.scope_kind != GcScopeKind::Branch || try_branch(tx, schema, &intent.scope_id)?))
}

fn sweep_row(row: &Record, postgres: bool) -> HistoryResult<SweepRow> {
    Ok(SweepRow {
        intent: intent_row(row)?,
        evidence: cell(row, 14)?,
        updated_ms: postgres.then(|| cell::<i64>(row, 15)).transpose()?,
    })
}

#[cfg(windows)]
impl crate::SqliteHandles {
    /// Release one local unplaced mount after the controller has proved
    /// loss. Recheck the operation, complete mount identity and both
    /// owner tokens in the same SQLite write as the conditional release.
    /// This entry point never runs on a PostgreSQL or Unix Store.
    pub fn release_lost_windows_mount(&self, intent: GcIntent) -> HistoryResult<bool> {
        if intent.kind != GcIntentKind::Mount
            || intent.scope_kind != layerfs_history::GcScopeKind::Branch
            || intent.uncertain
            || intent.workspace.is_none()
            || intent.owner_runtime.is_none()
            || intent.owner_boot.is_none()
            || intent.phase.is_some()
            || intent.sandbox.is_some()
            || intent.machine.is_some()
            || intent.machine_incarnation.is_some()
            || intent.sandbox_generation.is_some()
        {
            return Ok(false);
        }
        let count = self.history.write(|tx| {
            tx.execute(
                "gc_intent_release_windows_mount",
                params![
                    intent.op_id.to_vec(),
                    intent.owner_runtime.clone(),
                    intent.owner_boot.clone(),
                    intent.scope_id.clone(),
                    intent.workspace.map(|bytes| super::intents::hex(&bytes)),
                    intent.project.clone(),
                    intent.branch.clone(),
                ],
            )
        })?;
        if count == 0 {
            record_gc_debt(1, GcDebtReason::RowChanged);
        }
        Ok(count == 1)
    }
}

/// Applies the tuple-conditioned delete for one judged row.
///
/// The tuple is `(op_id, owner_runtime, owner_boot, evidence)` on SQLite and
/// adds `updated_ms` on PostgreSQL, using `IS` / `IS NOT DISTINCT FROM` for
/// the nullable members.  The text ends `RETURNING op_id` because
/// `Transaction::execute` counts the rows a statement returns: without it a
/// correct delete would report 0 for every release.  A zero count is "the row
/// changed, keep it" — drift included, never "nothing was dead".
pub(super) fn settle_dead_tuple(tx: &Transaction<'_>, row: &SweepRow) -> HistoryResult<usize> {
    let mut params = params![
        row.intent.op_id.to_vec(),
        row.intent.owner_runtime.clone(),
        row.intent.owner_boot.clone(),
        row.evidence.clone(),
    ];
    if let Some(updated_ms) = row.updated_ms {
        params.push(Param::I64(updated_ms));
    }
    tx.execute(RELEASE_TUPLE, params)
}

/// Lock and re-read the dead candidate before ordinary admission adopts it.
/// PostgreSQL's earlier scope read can race operator settlement even though
/// the scope's advisory keys are held. A changed candidate refuses admission;
/// the lock keeps its current tuple stable until the guarded delete commits.
/// A publication in flight on `expected`'s lane keys keeps its label:
/// `Busy`, nothing deleted. That `Busy` is the registration's own refusal:
/// only a mount registers outside the lane (`Mode::Admit`), so the mount that
/// meets a publication in flight here registers nothing, keeps no key after
/// its turn and registers on a later call; a removal registers and admits on
/// the lane, where the keys are already this backend's.
pub(super) fn release_adopted_postgresql(
    tx: &Transaction<'_>,
    expected: &GcIntent,
    schema: &str,
) -> HistoryResult<()> {
    if !try_keys(tx, schema, expected)? {
        return Err(HistoryError::Busy);
    }
    let rows = tx.query("gc_intent_adopt_locked", params![expected.op_id.to_vec()])?;
    let Some(raw) = rows.first() else {
        return Err(HistoryError::Busy);
    };
    let row = sweep_row(raw, true)?;
    if row.intent != *expected || settle_dead_tuple(tx, &row)? != 1 {
        return Err(HistoryError::Busy);
    }
    Ok(())
}

fn prune_rows(intent: &GcIntent, found: &mut Vec<SweepRow>) {
    if intent.kind == GcIntentKind::Merge && intent.branch.is_some() {
        found.retain(|row| {
            let other = &row.intent;
            other.kind != GcIntentKind::Merge
                || other.branch.is_none()
                || other.branch == intent.branch
        });
    }
}

fn done(state: &SweepState, extra_left: usize, reason: Option<GcDebtReason>) -> SweepOutcome {
    let left = extra_left
        .saturating_add(state.row_changed)
        .saturating_add(state.deferred);
    let reason = if left == 0 {
        None
    } else {
        Some(reason.unwrap_or(if state.deferred > 0 {
            GcDebtReason::Busy
        } else {
            GcDebtReason::RowChanged
        }))
    };
    SweepOutcome {
        released: state.released,
        left,
        reason,
    }
}

/// One batch: the lane key when `schema` names a PostgreSQL Store (a lane
/// write in flight is `Busy` before anything is read), then the locking
/// scan, then each row judged dead: on PostgreSQL a Commit on a Branch-scoped
/// row's Branch keeps that row ([`try_branch`]); the rest is deleted.
#[allow(clippy::too_many_arguments)]
fn sweep_batch(
    tx: &Transaction<'_>,
    intent: &GcIntent,
    plain_key: &'static str,
    params: &[Param],
    prune_merges: bool,
    schema: Option<&str>,
    owners: &OwnerView,
    place: &mut PlaceView,
    state: &mut SweepState,
) -> HistoryResult<Option<SweepOutcome>> {
    let postgres = schema.is_some();
    let key = scan_key(postgres, plain_key)?;
    if let Some(schema) = schema {
        if !try_lane(tx, schema)? {
            return Err(HistoryError::Busy);
        }
    }
    let rows = tx.query(key, params.to_vec())?;
    let mut found = rows
        .iter()
        .map(|row| sweep_row(row, postgres))
        .collect::<HistoryResult<Vec<SweepRow>>>()?;
    if prune_merges {
        prune_rows(intent, &mut found);
    }
    let unseen: Vec<&SweepRow> = found
        .iter()
        .filter(|row| !state.judged.contains(&row.intent.op_id))
        .collect();
    if unseen.is_empty() {
        return Ok(Some(done(state, 0, None)));
    }
    if state.examined >= MAX_CANDIDATES {
        return Ok(Some(done(state, unseen.len(), Some(GcDebtReason::TooMany))));
    }
    let take = BATCH
        .min(MAX_CANDIDATES.saturating_sub(state.examined))
        .min(unseen.len());
    if take == 0 {
        return Ok(Some(done(state, 0, None)));
    }
    let mut released = 0;
    for row in unseen.iter().take(take) {
        state.examined += 1;
        state.judged.insert(row.intent.op_id);
        if !place.settleable(&row.intent, postgres, owners)? {
            continue;
        }
        let kept = match schema {
            Some(schema) if row.intent.scope_kind == GcScopeKind::Branch => {
                !try_branch(tx, schema, &row.intent.scope_id)?
            }
            _ => false,
        };
        if kept {
            state.deferred += 1;
        } else if settle_dead_tuple(tx, row)? == 1 {
            released += 1;
        } else {
            state.row_changed += 1;
        }
    }
    state.released += released;
    let remaining = unseen.len().saturating_sub(take);
    let armed = TRACE.with_borrow(|trace| trace.is_some());
    if armed {
        state.batches.push(TraceBatch {
            key,
            statement: statement(postgres, key)?,
            params: params.to_vec(),
            examined: take,
            released,
        });
    }
    if state.examined >= MAX_CANDIDATES && remaining > 0 {
        return Ok(Some(done(state, remaining, Some(GcDebtReason::TooMany))));
    }
    // Continue: the next short transaction re-reads the conflict set, so a
    // row a retry re-inserted behind this batch is judged live there.  The
    // in-memory `judged` set is what keeps a 0-released row (`row-changed`,
    // deferred or live) from being re-applied forever.
    Ok(None)
}

/// Runs the failed admission's sweep and records the rows it could not release.
///
/// The caller reports its original refusal either way; this function never
/// replaces it.  A sweep transaction that fails (`Busy` from a row lock or a
/// publication in flight, a `40P01`, `Unknown` from a lost reply) is a
/// deferral: the dead rows stay for the next refused call.
pub(crate) fn sweep(
    provider: &HistoryProvider,
    intent: &GcIntent,
    plain_key: &'static str,
    params: Vec<Param>,
    prune_merges: bool,
) -> SweepOutcome {
    let owners = OwnerView::now();
    let mut place = PlaceView::for_intent(intent);
    let mut state = SweepState::default();
    let outcome = loop {
        let batch = if let Engine::Postgres(session) = &provider.engine {
            let schema = session.settings.schema.as_str();
            session.run_as(Mode::Admit, |backend| {
                sweep_batch(
                    &Transaction::new(backend),
                    intent,
                    plain_key,
                    &params,
                    prune_merges,
                    Some(schema),
                    &owners,
                    &mut place,
                    &mut state,
                )
            })
        } else {
            provider.write(|tx| {
                sweep_batch(
                    tx,
                    intent,
                    plain_key,
                    &params,
                    prune_merges,
                    None,
                    &owners,
                    &mut place,
                    &mut state,
                )
            })
        };
        match batch {
            Ok(Some(outcome)) => break outcome,
            Ok(None) => continue,
            Err(error) => {
                let reason = match error {
                    HistoryError::UnknownOutcome | HistoryError::UnknownOutcomeOp(_) => {
                        GcDebtReason::Unknown
                    }
                    _ => GcDebtReason::Busy,
                };
                let left = state.examined.saturating_sub(state.released).max(1);
                break SweepOutcome {
                    released: state.released,
                    left,
                    reason: Some(reason),
                };
            }
        }
    };
    let trace = Trace {
        batches: state.batches,
        released: outcome.released,
        left: outcome.left,
        reason: outcome.reason.map(GcDebtReason::as_str),
    };
    TRACE.with_borrow_mut(|armed| {
        if let Some(armed) = armed {
            *armed = trace;
        }
    });
    if outcome.left > 0 {
        if let Some(reason) = outcome.reason {
            record_gc_debt(outcome.left as u64, reason);
        }
    }
    outcome
}

/// The admission's conflict set, decoded and pruned, without deleting
/// anything: the item-5 seam's scan.
pub(crate) fn scan_candidates(
    provider: &HistoryProvider,
    plain_key: &'static str,
    params: Vec<Param>,
    prune_merges: bool,
    intent: &GcIntent,
) -> HistoryResult<Vec<Scanned>> {
    let postgres = postgres(provider);
    let key = scan_key(postgres, plain_key)?;
    let text = statement(postgres, key)?;
    let rows = if postgres {
        let Engine::Postgres(session) = &provider.engine else {
            unreachable!("postgres(provider) matched Engine::Postgres")
        };
        session.run_as(Mode::Admit, |backend| {
            Transaction::new(backend).query(key, params.clone())
        })?
    } else {
        provider.read(|tx| tx.query(key, params.clone()))?
    };
    let mut found = rows
        .iter()
        .map(|row| sweep_row(row, postgres))
        .collect::<HistoryResult<Vec<SweepRow>>>()?;
    if prune_merges {
        prune_rows(intent, &mut found);
    }
    Ok(found
        .into_iter()
        .map(|row| Scanned {
            row,
            key,
            statement: text,
            params: params.clone(),
        })
        .collect())
}

/// Applies one captured candidate through the tuple-conditioned delete in its
/// own write transaction, and records a zero count as `row-changed`. On
/// PostgreSQL a publication in flight on the row's lane keys is `Busy`.
pub(crate) fn apply_candidate(provider: &HistoryProvider, row: &SweepRow) -> HistoryResult<usize> {
    let count = if let Engine::Postgres(session) = &provider.engine {
        let schema = session.settings.schema.as_str();
        session.run_as(Mode::Admit, |backend| {
            let tx = Transaction::new(backend);
            if !try_keys(&tx, schema, &row.intent)? {
                return Err(HistoryError::Busy);
            }
            settle_dead_tuple(&tx, row)
        })?
    } else {
        provider.write(|tx| settle_dead_tuple(tx, row))?
    };
    if count == 0 {
        record_gc_debt(1, GcDebtReason::RowChanged);
    }
    Ok(count)
}
