//! Branch, project and path removals: marker writes in one write transaction.
//!
//! Split out of `history/admission.rs` to keep the product file under the
//! boundary guard's length limit; the items are the module's own.

use super::intents::*;
use layerfs_history::{Liveness, NodeId};

type Scan = (&'static str, Vec<Param>);

enum Scope<'a> {
    Branch(BranchId),
    Project(Option<&'a str>),
}

/// Only a call that reached admission may sweep after a rollback (#814).
/// Reuse its exact scan, including a project name read inside the transaction.
fn marker<T>(
    provider: &HistoryProvider,
    intent: &GcIntent,
    write: impl FnOnce(&Transaction<'_>, &mut Option<Scan>) -> HistoryResult<T>,
) -> HistoryResult<T> {
    let mut scan = None;
    let result = provider.write(|tx| write(tx, &mut scan));
    if let (Err(_), Some((key, params))) = (&result, scan) {
        super::sweep::sweep(provider, intent, key, params, false);
    }
    result
}

/// The same scope chooses the conflict scan and the exclusive advisory key.
/// A Branch removal also holds its project key shared. Check for live rows
/// before taking the exclusive key, then settle dead rows under the epoch.
fn admit(
    tx: &Transaction<'_>,
    provider: &HistoryProvider,
    intent: &GcIntent,
    stack: LayerStackId,
    target: Scope<'_>,
    scan: &mut Option<Scan>,
) -> HistoryResult<()> {
    let (statement, scope, exclusive) = match &target {
        Scope::Branch(branch) => (
            ALL_BRANCH,
            params![
                Some(stack.as_slice().to_vec()),
                branch.as_slice().to_vec(),
                intent.op_id.to_vec()
            ],
            (3, branch.as_slice()),
        ),
        Scope::Project(name) => (
            ALL_PROJECT,
            params![
                stack.as_slice().to_vec(),
                name.map(str::to_owned),
                intent.op_id.to_vec()
            ],
            (2, stack.as_slice()),
        ),
    };
    *scan = Some((statement, scope.clone()));
    let postgres = postgres(provider);
    let owners = &OwnerView::now();
    let mut place = PlaceView::for_intent(intent);
    if postgres {
        let catalog = provider.catalog_id;
        lock_store_shared(tx, catalog)?;
        if matches!(target, Scope::Branch(_)) {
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
        postgres,
        owners,
        &mut place,
    )?;
    if !found.is_empty() {
        return Err(classify(&found));
    }
    Ok(())
}

/// Validate the Branch and its parent before settling any rows. The writer
/// lane protects this read through the marker, even for a concurrent remove.
pub(crate) fn remove_branch(
    provider: &HistoryProvider,
    branch: BranchId,
    removed_ms: i64,
    intent: &GcIntent,
) -> HistoryResult<()> {
    let _physical = super::sqlite::removal_guard(
        provider,
        &super::sqlite::ScopeDesc::branch_removal(branch.as_slice(), intent.project_id.as_deref()),
        &intent.op_id,
    )?;
    marker(provider, intent, |tx, scan| {
        let record = live_branch(tx, branch)?;
        admit(
            tx,
            provider,
            intent,
            record.stack,
            Scope::Branch(branch),
            scan,
        )?;
        crate::history::graph::removal::mark_branch_removed(tx, &record, removed_ms)
    })
}

/// `project.delete`: the same-home retry classification, then admission and
/// the marker in one write transaction.
pub(crate) fn delete_stack(
    provider: &HistoryProvider,
    stack: LayerStackId,
    deleted_ms: i64,
    intent: &GcIntent,
) -> HistoryResult<GcDeletion> {
    let _physical = super::sqlite::removal_guard(
        provider,
        &super::sqlite::ScopeDesc::project_removal(stack.as_slice()),
        &intent.op_id,
    )?;
    marker(provider, intent, |tx, scan| {
        if let Some(recorded) = layerstack::stack_deleted_ms(tx, stack)? {
            return Ok(GcDeletion::Retired {
                deleted_ms: recorded,
            });
        }
        let live = layerstack::layer_stack(tx, stack)?;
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
        admit(
            tx,
            provider,
            intent,
            stack,
            Scope::Project(Some(record.name.as_str())),
            scan,
        )?;
        layerstack::mark_stack_deleted(tx, stack, deleted_ms)?;
        Ok(GcDeletion::Marked { deleted_ms })
    })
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
    let _physical = super::sqlite::removal_guard(
        provider,
        &super::sqlite::ScopeDesc::project_removal(request.stack.as_slice()),
        &intent.op_id,
    )?;
    marker(provider, intent, |tx, scan| {
        if layerstack::layer_stack(tx, request.stack)?.is_none() {
            return Err(HistoryError::Missing(Missing::LayerStack));
        }
        admit(
            tx,
            provider,
            intent,
            request.stack,
            Scope::Project(intent.project.as_deref()),
            scan,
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
    })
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
