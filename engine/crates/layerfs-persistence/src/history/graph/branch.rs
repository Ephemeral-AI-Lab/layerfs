//! Branch reads, coherent snapshots and zero-copy forks.
//!
//! A fork copies no content and no history rows: it records one base Layer or
//! one selected ancestor Commit and shares everything reachable from it. Forking
//! from a historical Commit uses that Commit's own base, never the source
//! Branch's current base, because the Branch may have advanced past it.

use super::super::params;
use super::super::statement::transaction::{Asked, Transaction};
use layerfs_history::error::{
    HistoryError, HistoryResult, HolderKind, HolderState, Missing, NameHolder, NameSource,
    NameTakenState,
};
use layerfs_history::identity::NodeId;
use layerfs_history::identity::{BranchId, CatalogId, CommitId, HistoryName, LayerStackId};
use layerfs_history::records::PathRemovalRecord;
use layerfs_history::records::{
    BranchRecord, BranchSnapshot, ForkRequest, ForkSource, Page, PageResult,
};
use layerfs_history::{ContextTarget, NamedSnapshot, NodeRecord, ReadContext};

use super::super::statement::rows::{
    branch_row, branch_row_at, cell, commit_row, layer_row, many, one, sql, stack_row, unsigned,
};
use crate::backend::seam::{Param, Record as Row, Value};
use layerfs_content::ObjectId;
use layerfs_history::catalog::query::{self, Context, Cursor, Range};
use layerfs_history::records::{CommitRecord, LayerStackRecord};

const BRANCH_BY_ID: &str = "branch_branch_by_id";

/// The same row without the visibility filter. Only rendering keeps a retired
/// Branch's name and stack; every decision a caller can act on (fork source,
/// name ownership, removal) uses the filtered [`branch`].
const BRANCH_BY_ID_ANY: &str = "branch_branch_by_id_any";

const BRANCH_BY_NAME: &str = "branch_branch_by_name";

const BRANCH_FIRST_PAGE: &str = "branch_branch_first_page";

const BRANCH_NEXT_PAGE: &str = "branch_branch_next_page";

const BRANCH_FROM_PAGE: &str = "branch_branch_from_page";

const BRANCH_NAME_TAKEN: &str = "branch_branch_name_taken";

const INSERT_BRANCH: &str = "branch_insert_branch";

/// Reads one Branch by identity.
pub(crate) fn branch(tx: &Transaction<'_>, id: BranchId) -> HistoryResult<Option<BranchRecord>> {
    one(tx, BRANCH_BY_ID, [id.as_slice()], branch_row)
}

/// Reads one Branch by identity without the visibility filter. Only
/// rendering uses it; every caller-facing lookup is filtered.
pub(crate) fn branch_any(
    tx: &Transaction<'_>,
    id: BranchId,
) -> HistoryResult<Option<BranchRecord>> {
    one(tx, BRANCH_BY_ID_ANY, [id.as_slice()], branch_row)
}

/// The typed `NameTaken` state for a name held in `stack`, live or retired;
/// `None` when no Branch row holds it. The query reads the retired holder on
/// purpose: a removed Branch still owns its name (spec 4.4).
pub(crate) fn name_taken(
    tx: &Transaction<'_>,
    stack: LayerStackId,
    name: &HistoryName,
) -> HistoryResult<Option<NameTakenState>> {
    one(
        tx,
        BRANCH_NAME_TAKEN,
        params![stack.as_slice(), name.as_str()],
        |row| {
            let name = cell::<String>(row, 0)?;
            let retired = cell::<i64>(row, 1)? != 0;
            let state = if retired {
                HolderState::Retired
            } else {
                HolderState::Live
            };
            Ok(NameTakenState::new(
                NameHolder::new(HolderKind::Branch, name, state),
                NameSource::Store,
            ))
        },
    )
}

/// The typed refusal for a Branch name that a row already holds.
pub(crate) fn taken(
    tx: &Transaction<'_>,
    stack: LayerStackId,
    name: &HistoryName,
) -> HistoryResult<HistoryError> {
    match name_taken(tx, stack, name)? {
        Some(state) => Ok(HistoryError::NameTaken(Box::new(state))),
        None => Err(HistoryError::Integrity("Branch name")),
    }
}

/// Reads one Branch by its name in a stack, through the unique name index.
pub(crate) fn branch_named(
    tx: &Transaction<'_>,
    stack: LayerStackId,
    name: &HistoryName,
) -> HistoryResult<Option<BranchRecord>> {
    one(
        tx,
        BRANCH_BY_NAME,
        params![stack.as_slice(), name.as_str()],
        branch_row,
    )
}

/// One Branch row with the rows its snapshot resolves to, read by one
/// statement: its LayerStack, its base Layer's root and its head Commit.
/// Each part stays undecoded until a caller checks it, in its own order.
pub(crate) struct SnapshotRows {
    pub(crate) branch: BranchRecord,
    row: Row,
}

/// The columns `columns` of `row` as a row of their own; `None` when the
/// first of them is NULL (a LEFT JOIN that found no row).
fn columns(row: &Row, columns: std::ops::Range<usize>) -> Option<Row> {
    match row.cells.get(columns.start) {
        None | Some(Value::Null) => None,
        Some(_) => Some(Row {
            cells: row.cells[columns].to_vec(),
        }),
    }
}

impl SnapshotRows {
    fn part(&self, range: std::ops::Range<usize>) -> Option<Row> {
        columns(&self.row, range)
    }
    /// The Branch's LayerStack, when its row exists.
    pub(crate) fn stack(&self) -> HistoryResult<Option<LayerStackRecord>> {
        self.part(6..11).as_ref().map(stack_row).transpose()
    }
    /// The root of the Branch's base Layer, when its row exists.
    pub(crate) fn base_root(&self) -> HistoryResult<Option<ObjectId>> {
        self.part(11..12)
            .map(|row| super::super::statement::rows::object(&row, 0))
            .transpose()
    }
    /// The Branch's head Commit, when it has one and its row exists.
    pub(crate) fn head(&self) -> HistoryResult<Option<CommitRecord>> {
        self.part(12..31).as_ref().map(commit_row).transpose()
    }
}

const SNAPSHOT: &str = "branch_snapshot";

const SNAPSHOT_NAMED: &str = "branch_snapshot_named";

/// Reads one Branch and the rows its snapshot resolves to in one statement.
pub(crate) fn snapshot_rows(
    tx: &Transaction<'_>,
    id: BranchId,
) -> HistoryResult<Option<SnapshotRows>> {
    snapshot_of(tx.query(SNAPSHOT, [id.as_slice()])?)
}

const SNAPSHOT_EPOCH: &str = "commit_snapshot_epoch";

/// [`snapshot_rows`] and the `project_epoch` of the Branch's LayerStack, from
/// one statement and so one snapshot: a publication's fence opens on the
/// rows it then checks (spec 5). `Some(None)` is a Branch whose project has
/// no epoch row.
pub(crate) fn snapshot_rows_with_epoch(
    tx: &Transaction<'_>,
    id: BranchId,
) -> HistoryResult<Option<(SnapshotRows, Option<i64>)>> {
    let mut rows = tx.query(SNAPSHOT_EPOCH, [id.as_slice()])?;
    let mut epoch = None;
    for row in &mut rows {
        epoch = match row.cells.pop() {
            Some(Value::Integer(epoch)) => Some(epoch),
            Some(Value::Null) => None,
            _ => return Err(HistoryError::Integrity("catalog row")),
        };
    }
    Ok(snapshot_of(rows)?.map(|rows| (rows, epoch)))
}

/// The one snapshot row of `rows`, decoded, if any.
fn snapshot_of(mut rows: Vec<Row>) -> HistoryResult<Option<SnapshotRows>> {
    if rows.len() > 1 {
        return Err(HistoryError::Integrity("catalog row count"));
    }
    let Some(row) = rows.pop() else {
        return Ok(None);
    };
    if row.cells.len() != 31 {
        return Err(HistoryError::Integrity("catalog row"));
    }
    Ok(Some(SnapshotRows {
        branch: branch_row(&row)?,
        row,
    }))
}

/// Reads one coherent Branch snapshot with every root it resolves to, in
/// one statement.
pub(crate) fn branch_snapshot(
    tx: &Transaction<'_>,
    id: BranchId,
) -> HistoryResult<Option<BranchSnapshot>> {
    Ok(branch_snapshot_with_stack_name(tx, id)?.map(|(snapshot, _)| snapshot))
}

/// [`branch_snapshot`] with the stack name its statement already reads.
pub(crate) fn branch_snapshot_with_stack_name(
    tx: &Transaction<'_>,
    id: BranchId,
) -> HistoryResult<Option<(BranchSnapshot, HistoryName)>> {
    snapshot_rows(tx, id)?.map(resolve).transpose()
}

/// The snapshot of Branch `branch` of the stack named `stack`, found by both
/// names in one statement: no row is no such stack, a row without a Branch
/// is no such Branch.
pub(crate) fn branch_snapshot_named(
    tx: &Transaction<'_>,
    stack: &HistoryName,
    branch: &HistoryName,
) -> HistoryResult<NamedSnapshot> {
    let rows = tx.query(SNAPSHOT_NAMED, params![stack.as_str(), branch.as_str()])?;
    match rows.first().map(|row| row.cells.first()) {
        None => return Ok(NamedSnapshot::NoStack),
        Some(Some(Value::Null)) if rows.len() == 1 => return Ok(NamedSnapshot::NoBranch),
        Some(_) => {}
    }
    let rows = snapshot_of(rows)?.ok_or(HistoryError::Integrity("catalog row"))?;
    resolve(rows).map(|(snapshot, _)| NamedSnapshot::Found(Box::new(snapshot)))
}

const CONTEXT_NAMED: &str = "read_context_named";

const CONTEXT_NODE: &str = "read_context_node";

/// Columns of a context statement's rows: the kind (0 the context row, 1 a
/// marker row), the stack (5), the Branch (6), the Commit (19), the Layer
/// (8), the node's serial, the recorded Branch (6) and a marker (3).
const CONTEXT_COLUMNS: usize = 49;

/// A read call's context in one statement (#818 R5): PostgreSQL's
/// [`layerfs_history::HistoryCatalog::read_context`]. The rows are one
/// context row, then one row per marker of the stack, the markers that
/// `path_removals` loads; no row is no such stack.
pub(crate) fn read_context(
    tx: &Transaction<'_>,
    project: &HistoryName,
    target: &ContextTarget,
) -> HistoryResult<ReadContext> {
    let (key, params) = context_statement(project, target);
    context_of(tx.query(key, params)?, target)
}

/// The statement [`read_context`] sends, and its parameters.
pub(crate) fn context_statement(
    project: &HistoryName,
    target: &ContextTarget,
) -> (&'static str, Vec<Param>) {
    let project = project.as_str();
    match target {
        ContextTarget::Main => (CONTEXT_NAMED, params![project, None::<String>]),
        ContextTarget::Branch(name) => {
            let name = Some(name.as_str().to_owned());
            (CONTEXT_NAMED, params![project, name])
        }
        ContextTarget::Node(node) => {
            let id = Some(node.as_slice().to_vec());
            let (commit, layer) = match node {
                NodeId::Commit(_) => (id, None),
                NodeId::Layer(_) => (None, id),
            };
            (CONTEXT_NODE, params![project, commit, layer])
        }
    }
}

/// Decodes a context statement's rows in the order a read checks them: the
/// stack, the Branch, the node, then its serial, markers and recorded
/// Branch, which are kept only when the node was found.
fn context_of(rows: Vec<Row>, target: &ContextTarget) -> HistoryResult<ReadContext> {
    let mut rows = rows.into_iter();
    let Some(first) = rows.next() else {
        return Ok(ReadContext::default());
    };
    let kind = |row: &Row| -> HistoryResult<i64> {
        if row.cells.len() != CONTEXT_COLUMNS {
            return Err(HistoryError::Integrity("catalog row"));
        }
        cell::<i64>(row, 0)
    };
    if kind(&first)? != 0 {
        return Err(HistoryError::Integrity("catalog row"));
    }
    let stack = columns(&first, 1..6).ok_or(HistoryError::Integrity("catalog row"))?;
    let mut context = ReadContext {
        stack: Some(stack_row(&stack)?),
        ..ReadContext::default()
    };
    if matches!(target, ContextTarget::Branch(_)) {
        let Some(branch) = columns(&first, 6..12) else {
            return Ok(context);
        };
        context.branch = Some(branch_row(&branch)?);
    }
    let commit = columns(&first, 12..31)
        .as_ref()
        .map(commit_row)
        .transpose()?;
    let layer = columns(&first, 31..39)
        .as_ref()
        .map(layer_row)
        .transpose()?;
    context.node = match (commit, layer) {
        (Some(commit), None) => Some(NodeRecord::Commit(Box::new(commit))),
        (None, Some(layer)) => Some(NodeRecord::Layer(layer)),
        (None, None) => return Ok(context),
        (Some(_), Some(_)) => return Err(HistoryError::Integrity("catalog row")),
    };
    // The serial with the markers, and the recorded Branch, each decoded
    // into its own result: a caller meets a bad one where it read that
    // part before, after the ownership check and the tree's open.
    let removals = || -> HistoryResult<_> {
        let serial = unsigned(&first, 39)?;
        let mut markers = Vec::with_capacity(rows.len());
        for row in rows {
            if kind(&row)? != 1 {
                return Err(HistoryError::Integrity("path marker"));
            }
            markers.push(PathRemovalRecord {
                path: cell(&row, 46)?,
                frontier_serial: unsigned(&row, 47)?,
                removed_ms: cell::<i64>(&row, 48)?,
            });
        }
        Ok(Some((serial, markers)))
    };
    context.removals = Some(removals());
    context.recorded = Some(columns(&first, 40..46).as_ref().map(branch_row).transpose());
    Ok(context)
}

/// The snapshot one Branch's rows resolve to, checked, with its stack's name.
fn resolve(rows: SnapshotRows) -> HistoryResult<(BranchSnapshot, HistoryName)> {
    let stack = rows
        .stack()?
        .ok_or(HistoryError::Integrity("Branch LayerStack"))?;
    let base_root = rows
        .base_root()?
        .ok_or(HistoryError::Missing(Missing::Layer))?;
    let record = rows.branch.clone();
    let head_root = match record.head_commit {
        Some(_) => {
            let commit = rows
                .head()?
                .ok_or(HistoryError::Integrity("Branch head Commit"))?;
            if commit.base_layer != record.base_layer || commit.stack != record.stack {
                return Err(HistoryError::Integrity("Branch head ancestry"));
            }
            Some(commit.root)
        }
        None => None,
    };
    let snapshot = BranchSnapshot {
        branch: record,
        head_root,
        base_root,
        effective_root: head_root.unwrap_or(base_root),
        scope: stack.scope,
        profile: stack.profile,
    };
    Ok((snapshot, stack.name))
}

/// Reads one stack's Branches in name order, one bounded page at a time.
pub(crate) fn branches(
    tx: &Transaction<'_>,
    catalog: CatalogId,
    incarnation: u64,
    key: &[u8; 32],
    stack: LayerStackId,
    page: &Page,
) -> HistoryResult<PageResult<BranchRecord>> {
    page.check()?;
    if super::layerstack::layer_stack(tx, stack)?.is_none() {
        return Err(HistoryError::Missing(Missing::LayerStack));
    }
    let capacity = query::capacity(page.limit, BranchRecord::MAXIMUM_ENCODED_BYTES)?;
    let window = capacity as i64 + 1;
    let context = Context {
        key,
        catalog,
        incarnation,
        range: Range::BranchNames,
        subject: stack.as_slice(),
    };
    let after = match &page.cursor {
        None => None,
        Some(bytes) => {
            let cursor = query::decode(context, bytes)?;
            if !cursor.anchor.is_empty() {
                return Err(HistoryError::InvalidInput("page cursor anchor"));
            }
            {
                let record = branch(tx, BranchId::from_slice(&cursor.position)?)?
                    .ok_or(HistoryError::Integrity("page cursor position"))?;
                if record.stack != stack {
                    return Err(HistoryError::Integrity("page cursor ownership"));
                }
                Some(record.name.as_str().to_owned())
            }
        }
    };
    let records = match after {
        Some(name) => many(
            tx,
            BRANCH_NEXT_PAGE,
            params![stack.as_slice(), name, window],
            branch_row,
        )?,
        None => many(
            tx,
            BRANCH_FIRST_PAGE,
            params![stack.as_slice(), window],
            branch_row,
        )?,
    };
    let more = records.len() > capacity;
    query::page(records, capacity, more, |record| {
        query::encode(
            context,
            &Cursor {
                anchor: Vec::new(),
                position: record.id.as_slice().to_vec(),
            },
        )
        .map(Some)
    })
}

/// Reads one stack's Branches in name order from `from` on (after it, or at
/// it too when `inclusive`), at most `limit`, through the name index.
pub(crate) fn branches_from(
    tx: &Transaction<'_>,
    stack: LayerStackId,
    from: &str,
    inclusive: bool,
    limit: u16,
) -> HistoryResult<Vec<BranchRecord>> {
    if limit == 0 || limit > layerfs_history::records::MAXIMUM_PAGE_RECORDS {
        return Err(HistoryError::InvalidInput("page limit"));
    }
    if super::layerstack::layer_stack(tx, stack)?.is_none() {
        return Err(HistoryError::Missing(Missing::LayerStack));
    }
    let statement = if inclusive {
        BRANCH_FROM_PAGE
    } else {
        BRANCH_NEXT_PAGE
    };
    many(
        tx,
        statement,
        params![stack.as_slice(), from.to_owned(), i64::from(limit)],
        branch_row,
    )
}

const BRANCH_FROM_PAGE_CHECKED: &str = "branch_from_page_checked";
const BRANCH_NEXT_PAGE_CHECKED: &str = "branch_next_page_checked";

/// PostgreSQL single-statement [`branches_from`] (layerfs-project#290 R2):
/// checks stack visibility and reads the ordered Branch page in one fenced
/// autocommit snapshot, avoiding `BEGIN`/`COMMIT` round trips.
pub(crate) fn branches_from_checked(
    tx: &Transaction<'_>,
    stack: LayerStackId,
    from: &str,
    inclusive: bool,
    limit: u16,
) -> HistoryResult<Vec<BranchRecord>> {
    if limit == 0 || limit > layerfs_history::records::MAXIMUM_PAGE_RECORDS {
        return Err(HistoryError::InvalidInput("page limit"));
    }
    let statement = if inclusive {
        BRANCH_FROM_PAGE_CHECKED
    } else {
        BRANCH_NEXT_PAGE_CHECKED
    };
    let rows = tx.query(
        statement,
        params![stack.as_slice(), from.to_owned(), i64::from(limit)],
    )?;
    let mut stack_found = false;
    let mut records = Vec::new();
    for row in rows {
        let kind = cell::<i64>(&row, 0)?;
        match kind {
            0 => stack_found = true,
            1 => records.push(branch_row_at(&row, 1)?),
            _ => return Err(HistoryError::Integrity("branch page row")),
        }
    }
    if !stack_found {
        return Err(HistoryError::Missing(Missing::LayerStack));
    }
    // The generation fence wraps the query in a join. Its input has already
    // selected the bounded page in the index's C collation.
    records.sort_unstable_by(|left, right| left.name.as_str().cmp(right.name.as_str()));
    Ok(records)
}

/// [`branch`]'s read, for [`Transaction::ahead`].
pub(crate) fn ask_branch(id: BranchId) -> Asked {
    (BRANCH_BY_ID, params![id.as_slice()])
}

/// The reads that a new Branch's identity and name are free.
pub(crate) fn ask_free(stack: LayerStackId, branch: BranchId, name: &HistoryName) -> [Asked; 2] {
    [
        (BRANCH_BY_ID_ANY, params![branch.as_slice()]),
        (BRANCH_NAME_TAKEN, params![stack.as_slice(), name.as_str()]),
    ]
}

/// The snapshot a write of Branch `id` returns, and `fence`'s last read.
pub(crate) fn ask_written(id: BranchId, fence: &crate::gc::fence::Fence) -> [Asked; 2] {
    [(SNAPSHOT, params![id.as_slice()]), fence.ask_confirm()]
}

/// What [`fork`] reads, in its order. The selected Commit's lineage row is
/// checked and cached for [`super::super::lineage::ancestry::is_ancestor`];
/// when the Commit is its source Branch's head, no second lineage read runs.
fn fork_reads(request: &ForkRequest) -> Vec<Asked> {
    use super::{commit::ask_commit, layerstack::ask_layer, layerstack::ask_stack};
    let line = super::super::lineage::records::ask_commit_line;
    let mut reads = vec![
        ask_stack(request.stack),
        crate::gc::fence::ask_open(request.stack),
        ask_stack(request.stack),
    ];
    reads.extend(ask_free(request.stack, request.branch, &request.name));
    match request.source {
        ForkSource::Layer(layer) => reads.push(ask_layer(layer)),
        ForkSource::Commit { branch, commit } => {
            reads.extend([ask_branch(branch), ask_commit(commit), line(commit)]);
        }
    }
    reads
}

/// Result of one [`fork`] write attempt.
pub(crate) enum ForkStep {
    Done(Box<BranchSnapshot>),
    /// Fast checks did not settle ancestry; verify full DAG reachability
    /// outside the writer lane and revalidate this head and epoch.
    VerifyDag {
        source_head: CommitId,
        epoch: i64,
    },
}

/// Creates one Branch that shares the selected ancestry.
pub(crate) fn fork(
    tx: &Transaction<'_>,
    request: &ForkRequest,
    verified: Option<(CommitId, i64)>,
) -> HistoryResult<ForkStep> {
    // Spec 5: a fork is a write and takes the project epoch fence. The stack
    // is read once to refuse a missing project with `Missing`, the fence
    // opens, and the stack is read again so a removal that committed in the
    // window is visible (its row is filtered); one that commits later changes
    // the epoch `confirm` re-checks. Forking from a Branch a removal retires
    // in that window is therefore never green-lit. The reads run in this
    // order on the server, in one message or in one each.
    tx.ahead(|| fork_reads(request))?;
    let _ = super::layerstack::layer_stack(tx, request.stack)?
        .ok_or(HistoryError::Missing(Missing::LayerStack))?;
    let fence = crate::gc::fence::open(tx, request.stack)?;
    let _ = super::layerstack::layer_stack(tx, request.stack)?
        .ok_or(HistoryError::Missing(Missing::LayerStack))?;
    if branch_any(tx, request.branch)?.is_some() {
        return Err(taken(tx, request.stack, &request.name)?);
    }
    if let Some(state) = name_taken(tx, request.stack, &request.name)? {
        return Err(HistoryError::NameTaken(Box::new(state)));
    }
    let (base_layer, head_commit) = match request.source {
        ForkSource::Layer(layer) => {
            let record = super::layerstack::layer(tx, layer)?
                .ok_or(HistoryError::Missing(Missing::Layer))?;
            if record.stack != request.stack {
                return Err(HistoryError::Integrity("Layer ownership"));
            }
            (layer, None)
        }
        ForkSource::Commit {
            branch: source_branch,
            commit,
        } => {
            // The marker-filtered lookup: a Branch a removal retired before
            // this point cannot start a fork, even from a Commit it retained.
            // The unfiltered row would keep resolving provenance and let the
            // fork outlive the removal that won the race.
            let source =
                self::branch(tx, source_branch)?.ok_or(HistoryError::Missing(Missing::Branch))?;
            if source.stack != request.stack {
                return Err(HistoryError::Integrity("Branch ownership"));
            }
            let selected =
                super::commit::commit(tx, commit)?.ok_or(HistoryError::Missing(Missing::Commit))?;
            if selected.stack != request.stack {
                return Err(HistoryError::Integrity("Commit ownership"));
            }
            let read = tx.remembering();
            let target = super::super::lineage::records::commit_line(&read, commit)?;
            let held = if source.head_commit == Some(commit)
                || source
                    .head_commit
                    .is_some_and(|head| verified == Some((head, fence.epoch())))
            {
                true
            } else {
                let (source_newest, same_run) = match source.head_commit {
                    Some(head) => {
                        let line = super::super::lineage::records::commit_line(&read, head)?;
                        (
                            line.newest,
                            line.run == target.run && target.depth <= line.depth,
                        )
                    }
                    None => (
                        super::super::lineage::records::layer_line(&read, source.base_layer)?
                            .height,
                        false,
                    ),
                };
                // Check newest/same-run/absorption before walking first-parent
                // runs, and offload full DAG merge exploration off the writer lane.
                if target.newest > source_newest {
                    false
                } else if same_run
                    || super::super::lineage::records::absorbed_height(&read, &target)?
                        <= source_newest
                {
                    true
                } else if let Some(head) = source.head_commit {
                    if super::commit::ancestry_contains(&read, Some(head), commit)? {
                        true
                    } else {
                        return Ok(ForkStep::VerifyDag {
                            source_head: head,
                            epoch: fence.epoch(),
                        });
                    }
                } else {
                    false
                }
            };
            if !held {
                return Err(HistoryError::NotInHistory("Commit"));
            }
            (selected.base_layer, Some(commit))
        }
    };
    let branch = params![
        request.branch.as_slice(),
        request.stack.as_slice(),
        request.name.as_str(),
        base_layer.as_slice(),
        head_commit.map(|id| id.to_bytes().to_vec()),
        match request.source {
            ForkSource::Layer(id) => id.as_slice().to_vec(),
            ForkSource::Commit { commit, .. } => commit.as_slice().to_vec(),
        },
    ];
    tx.ahead(|| {
        let mut asked = vec![(INSERT_BRANCH, branch.clone())];
        asked.extend(ask_written(request.branch, &fence));
        asked
    })?;
    tx.execute(INSERT_BRANCH, branch).map_err(sql)?;
    let snapshot =
        branch_snapshot(tx, request.branch)?.ok_or(HistoryError::Integrity("Branch insertion"))?;
    fence.confirm(tx)?;
    Ok(ForkStep::Done(Box::new(snapshot)))
}
