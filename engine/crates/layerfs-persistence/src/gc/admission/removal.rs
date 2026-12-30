//! Branch, project and path removals: marker writes in one write transaction.
//!
//! Split out of `history/admission.rs` to keep the product file under the
//! boundary guard's length limit; the items are the module's own.

use super::intents::*;
use layerfs_history::{Liveness, NodeId};

/// The admission every removal runs before its marker, inside the marker's
/// own write transaction. On PostgreSQL it takes the Store key shared, the
/// project key shared too when `hold_project` (a Branch removal), scans once
/// for a live conflicting intent and then takes the scope's own key
/// `exclusive` (class, id). On both backends it then holds the project epoch
/// and scans again, settling the intents dead owners left. `scan` is the
/// statement and its parameters; a conflict is refused as [`classify`] names
/// it. The eight parameters are one transaction's own state, the two keys it
/// takes and the one scan it runs; bundling them would hide that they always
/// travel together and are never defaulted.
#[allow(clippy::too_many_arguments)]
fn admit(
    tx: &Transaction<'_>,
    provider: &HistoryProvider,
    owners: &OwnerView,
    intent: &GcIntent,
    stack: LayerStackId,
    hold_project: bool,
    exclusive: (u8, &[u8]),
    scan: (&str, Vec<Param>),
) -> HistoryResult<()> {
    let postgres = postgres(provider);
    let (statement, scope) = scan;
    let mut place = PlaceView::for_intent(intent);
    if postgres {
        let catalog = provider.catalog_id;
        lock_store_shared(tx, catalog)?;
        if hold_project {
            lock_scope(tx, catalog, 2, stack.as_slice(), true)?;
        }
        let mut live = Vec::new();
        for intent in query(tx, statement, scope.clone())? {
            if place.settleable(&intent, postgres, owners)? {
                continue;
            }
            let mut intent = intent;
            if place.liveness(&intent, postgres, owners)? == Liveness::Uncertain {
                intent.uncertain = true;
            }
            live.push(intent);
        }
        if !live.is_empty() {
            return Err(classify(&live));
        }
        lock_scope(tx, catalog, exclusive.0, exclusive.1, false)?;
    }
    epoch_hold(tx, postgres, stack)?;
    let found = settle_dead(
        tx,
        query(tx, statement, scope)?,
        super::sweep::schema(provider),
        owners,
        &mut place,
    )?;
    if !found.is_empty() {
        return Err(classify(&found));
    }
    Ok(())
}

/// `branch.remove`: scan the Branch scope and write the marker in one write
/// transaction. With `holder`, the call's registered label, each read of the
/// Branch reads that label, and one no longer live refuses there.
pub(crate) fn remove_branch(
    provider: &HistoryProvider,
    branch: BranchId,
    removed_ms: i64,
    intent: &GcIntent,
    holder: Option<[u8; 16]>,
) -> HistoryResult<()> {
    // `admit_ran` is set only after the pre-admission Branch read passed and
    // the pair is stored; the failure-path sweep is gated on it, never on
    // "any Err" (#814 I5).
    let mut admit_ran = false;
    let mut scan: Option<(&'static str, Vec<Param>)> = None;
    let result = provider.write(|tx| {
        let owners = OwnerView::now();
        let record =
            branch::branch_at(tx, branch, holder)?.ok_or(HistoryError::Missing(Missing::Branch))?;
        let pair = (
            ALL_BRANCH,
            params![
                Some(record.stack.as_slice().to_vec()),
                branch.as_slice().to_vec(),
                intent.op_id.to_vec()
            ],
        );
        scan = Some((pair.0, pair.1.clone()));
        admit_ran = true;
        admit(
            tx,
            provider,
            &owners,
            intent,
            record.stack,
            true,
            (3, branch.as_slice()),
            pair,
        )?;
        crate::history::graph::removal::mark_branch_removed(tx, branch, removed_ms, holder)
    });
    if result.is_err() && admit_ran {
        if let Some((key, params)) = scan.take() {
            super::sweep::sweep(provider, intent, key, params, false);
        }
    }
    result
}

/// `project.delete`: the same-home retry classification, then admission and
/// the marker in one write transaction. With `holder`, the call's registered
/// label, the read of a live stack reads that label, and one no longer live
/// refuses there; a retired or absent project answers as before.
pub(crate) fn delete_stack(
    provider: &HistoryProvider,
    stack: LayerStackId,
    deleted_ms: i64,
    intent: &GcIntent,
    holder: Option<[u8; 16]>,
) -> HistoryResult<GcDeletion> {
    // The scan binds the Stack record's name (`$2`), which a re-derivation
    // from the intent cannot carry (an unnamed `project_removal_from_id`
    // intent).  The slot is filled only after the `stack_deleted_ms`/
    // `layer_stack` reads pass; an early `Retired`/`Absent` leaves it `None`
    // and `admit_ran` false, so the failure-path sweep does not run.
    let mut admit_ran = false;
    let mut scan: Option<(&'static str, Vec<Param>)> = None;
    let result = provider.write(|tx| {
        let owners = OwnerView::now();
        if let Some(recorded) = layerstack::stack_deleted_ms(tx, stack)? {
            return Ok(GcDeletion::Retired {
                deleted_ms: recorded,
            });
        }
        let live = layerstack::layer_stack_at(tx, stack, holder)?;
        let Some(record) = live else {
            return Ok(match layerstack::stack_deleted_ms(tx, stack)? {
                Some(recorded) => GcDeletion::Retired {
                    deleted_ms: recorded,
                },
                None => GcDeletion::Absent,
            });
        };
        // A stale index or receipt must never retire a different live project.
        // Legacy id-only calls still use the name from this transaction.
        if intent
            .project
            .as_deref()
            .is_some_and(|name| name != record.name.as_str())
        {
            return Err(HistoryError::Conflict("project name and Stack disagree"));
        }
        let pair = (
            ALL_PROJECT,
            params![
                stack.as_slice().to_vec(),
                Some(record.name.as_str().to_owned()),
                intent.op_id.to_vec()
            ],
        );
        scan = Some((pair.0, pair.1.clone()));
        admit_ran = true;
        admit(
            tx,
            provider,
            &owners,
            intent,
            stack,
            false,
            (2, stack.as_slice()),
            pair,
        )?;
        layerstack::mark_stack_deleted(tx, stack, deleted_ms, holder)?;
        Ok(GcDeletion::Marked { deleted_ms })
    });
    if result.is_err() && admit_ran {
        if let Some((key, params)) = scan.take() {
            super::sweep::sweep(provider, intent, key, params, false);
        }
    }
    result
}

/// `project.hide_path`: admission first, then the marker and epoch bump in
/// the same write transaction. `checked` names the heads the caller
/// validated the path against: the marker is written only while every head
/// of the project is one of them.
pub(crate) fn remove_path(
    provider: &HistoryProvider,
    request: &PathRemovalRequest,
    checked: &[NodeId],
    intent: &GcIntent,
) -> HistoryResult<PathRemovalOutcome> {
    let postgres = postgres(provider);
    let mut admit_ran = false;
    let mut scan: Option<(&'static str, Vec<Param>)> = None;
    let result = provider.write(|tx| {
        let owners = OwnerView::now();
        if layerstack::layer_stack(tx, request.stack)?.is_none() {
            return Err(HistoryError::Missing(Missing::LayerStack));
        }
        let pair = (
            ALL_PROJECT,
            params![
                request.stack.as_slice().to_vec(),
                intent.project.clone(),
                intent.op_id.to_vec()
            ],
        );
        scan = Some((pair.0, pair.1.clone()));
        admit_ran = true;
        admit(
            tx,
            provider,
            &owners,
            intent,
            request.stack,
            false,
            (2, request.stack.as_slice()),
            pair,
        )?;
        let key = trace_key(&provider.trace_salt, request.stack, &request.path);
        let stored = one(
            tx,
            "paths_marker",
            [request.stack.as_slice(), key.as_slice()],
            |row| {
                Ok((
                    cell::<Vec<u8>>(row, 0)?,
                    unsigned(row, 1)?,
                    cell::<i64>(row, 2)?,
                ))
            },
        )?;
        let stack_high = position::stack_high_water(tx, request.stack)?;
        if let Some((stored_path, frontier, removed)) = &stored {
            if stored_path != &request.path {
                return Err(HistoryError::Integrity("path marker key"));
            }
            if stack_high <= *frontier {
                return Ok(PathRemovalOutcome {
                    kind: PathRemovalKind::UpToDate,
                    stack: request.stack,
                    path: stored_path.clone(),
                    frontier_serial: *frontier,
                    removed_ms: *removed,
                });
            }
        }
        // Spec 5: the PostgreSQL marker transaction bumps the project epoch
        // BEFORE it reads the frontier `next_history_serial - 1`. A writer
        // that read the old epoch is then either fenced by its `confirm`
        // re-check or, if it committed first, included in this frontier read.
        // SQLite's single `BEGIN IMMEDIATE` transaction already excludes a
        // writer from the read, so it bumps after the marker there.
        if postgres {
            let advanced = tx.execute("paths_advance_epoch", [request.stack.as_slice()])?;
            if advanced != 1 {
                return Err(HistoryError::Conflict("project epoch"));
            }
        }
        // Both reads run after the epoch bump, so these are the heads the
        // marker is written for: on PostgreSQL each statement has its own
        // snapshot, and after the bump no writer can commit a new head
        // before this transaction ends (its `confirm` re-check needs the row
        // this one holds); SQLite's `BEGIN IMMEDIATE` admits no writer.
        // Every head must be one the caller checked; a Branch removed since,
        // or forked since at a checked head, adds no unchecked tree.
        let mut checked = checked.to_vec();
        checked.sort_unstable();
        if heads(tx, request.stack)?
            .iter()
            .any(|head| checked.binary_search(head).is_err())
        {
            return Err(HistoryError::Conflict("project heads"));
        }
        let frontier = position::high_water(tx)?;
        paths::mark(
            tx,
            request.stack,
            &request.path,
            &provider.trace_salt,
            frontier,
            request.removed_ms,
        )?;
        let advanced = if postgres {
            1
        } else {
            tx.execute("paths_advance_epoch", [request.stack.as_slice()])?
        };
        if advanced != 1 {
            return Err(HistoryError::Conflict("project epoch"));
        }
        Ok(PathRemovalOutcome {
            kind: PathRemovalKind::Removed,
            stack: request.stack,
            path: request.path.clone(),
            frontier_serial: frontier,
            removed_ms: request.removed_ms,
        })
    });
    // A marker write can fail after `admit()` settled a dead row (`paths::mark`
    // writes `path_removed`, then `paths_advance_epoch` refuses), which is the
    // one SQLite removal refusal a sweep of the whole marker transaction is
    // needed for; `admit_ran` also covers a plain conflict refusal.
    if result.is_err() && admit_ran {
        if let Some((key, params)) = scan.take() {
            super::sweep::sweep(provider, intent, key, params, false);
        }
    }
    result
}

/// The heads a read of the project sees: its stack's head Layer and every
/// live Branch's head. Called after the marker transaction's epoch
/// bump, so the stack row is read there too.
fn heads(tx: &Transaction<'_>, stack: LayerStackId) -> HistoryResult<Vec<NodeId>> {
    let record =
        layerstack::layer_stack(tx, stack)?.ok_or(HistoryError::Missing(Missing::LayerStack))?;
    let mut heads = vec![NodeId::Layer(record.head_layer)];
    let mut from = String::new();
    loop {
        let limit = layerfs_history::records::MAXIMUM_PAGE_RECORDS;
        let page = branch::branches_from(tx, stack, &from, from.is_empty(), limit)?;
        let full = page.len() == usize::from(limit);
        let Some(last) = page.last().map(|record| record.name.as_str().to_owned()) else {
            break;
        };
        heads.extend(page.into_iter().map(|record| {
            record
                .head_commit
                .map_or(NodeId::Layer(record.base_layer), NodeId::Commit)
        }));
        if !full {
            break;
        }
        from = last;
    }
    Ok(heads)
}

/// Every live intent recorded at one scope, for `store.status` and tests.
pub(crate) fn intents(
    provider: &HistoryProvider,
    scope_kind: GcScopeKind,
    scope_id: &[u8],
) -> HistoryResult<Vec<GcIntent>> {
    provider.read(|tx| query(tx, LIST, params![scope_kind.as_str(), scope_id.to_vec()]))
}
