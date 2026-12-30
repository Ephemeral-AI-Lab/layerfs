//! LayerStack creation, Layer publication, reads and the publication chain.
//!
//! Publication is a bounded metadata operation with no content traversal: a
//! Layer records a root the caller already saved; besides its own row it writes
//! its lineage (`lineage.rs`) and one conditional stack-head advance. All of it
//! happens inside the caller's transaction, so a refused advance inserts
//! nothing.
//!
//! An exact earlier publication is checked before any expected-head comparison,
//! because asking twice is idempotent while a re-read of the head is not: the
//! stack may legitimately have advanced since the first successful publication.

use super::super::params;
use super::super::statement::transaction::{Asked, Transaction};
use crate::backend::seam::{Param, Record as Row};
use layerfs_content::ObjectId;
use layerfs_history::error::{
    HistoryError, HistoryResult, HolderKind, HolderState, Missing, MovedState, NameHolder,
    NameSource, NameTakenState,
};
use layerfs_history::identity::{CatalogId, HistoryName, LayerId, LayerStackId};
use layerfs_history::records::{
    AddLayerOutcome, AddLayerRequest, CommitRecord, LayerRecord, LayerStackRecord, Page,
    PageResult, Publication, StackInitialization,
};

use super::super::statement::rows::{
    cell, layer_column, layer_row, many, one, sql, stack_column, stack_row, stack_row_at,
};
use layerfs_history::catalog::query::{self, Context, Cursor, Range};

const STACK_BY_ID: &str = "layerstack_stack_by_id";

/// [`STACK_BY_ID`] with the label of a removal at project scope, first.
const STACK_BY_ID_HELD: &str = "layerstack_stack_by_id_held";

/// An Init's reads of the project it creates, with its own label.
const INIT_HELD: &str = "layerstack_init_held";

const STACK_BY_NAME: &str = "layerstack_stack_by_name";

const STACK_FIRST_PAGE: &str = "layerstack_stack_first_page";

const STACK_NEXT_PAGE: &str = "layerstack_stack_next_page";

const LAYER_BY_ID: &str = "layerstack_layer_by_id";

const LAYER_ROOT: &str = "layerstack_layer_root";

const PUBLICATIONS: &str = "layerstack_publications";

const INSERT_STACK: &str = "layerstack_insert_stack";

const INSERT_LAYER: &str = "layerstack_insert_layer";

const STACK_NAME_TAKEN: &str = "layerstack_stack_name_taken";

const ADVANCE_STACK: &str = "layerstack_advance_stack";

const STACK_HEAD: &str = "layerstack_stack_head";

const LAYER_BY_SOURCE: &str = "layerstack_layer_by_source";

const INSERT_PROJECT_EPOCH: &str = "layerstack_insert_project_epoch";

const BUMP_PROJECT_EPOCH: &str = "layerstack_bump_project_epoch";

const INSERT_RETIRED: &str = "layerstack_insert_retired";

const DELETED_MS: &str = "layerstack_deleted_ms";

/// Creates the genesis Layer and the stack in one transaction. With
/// `holder`, the Init's own label, both reads of the stack read that label
/// too, and one no longer live refuses before anything is written.
pub(crate) fn initialize_layerstack(
    tx: &Transaction<'_>,
    request: &StackInitialization,
    holder: Option<[u8; 16]>,
) -> HistoryResult<LayerStackRecord> {
    if init_stack(tx, request.stack, holder)?.is_some() {
        return Err(HistoryError::Integrity("LayerStack identity"));
    }
    if let Some(state) = name_taken(tx, &request.name)? {
        return Err(HistoryError::NameTaken(Box::new(state)));
    }
    let genesis = LayerId::derive(request.stack, None, request.genesis_root);
    let serial = super::super::counters::position::next_serial(tx)?;
    tx.execute(
        INSERT_STACK,
        params![
            request.stack.as_slice(),
            request.name.as_str(),
            request.scope.as_bytes().as_slice(),
            request.profile.as_bytes().as_slice(),
            genesis.as_slice(),
        ],
    )
    .map_err(sql)?;
    tx.execute(INSERT_PROJECT_EPOCH, [request.stack.as_slice()])
        .map_err(sql)?;
    tx.execute(
        INSERT_LAYER,
        params![
            genesis.as_slice(),
            request.stack.as_slice(),
            Option::<Vec<u8>>::None,
            request.genesis_root.as_bytes().as_slice(),
            Option::<Vec<u8>>::None,
            Option::<Vec<u8>>::None,
            i64::try_from(request.logical).map_err(|_| HistoryError::Capacity("logical bytes"))?,
            Vec::<u8>::new(),
            i64::try_from(serial).map_err(|_| HistoryError::Capacity("history serials"))?,
        ],
    )
    .map_err(sql)?;
    super::super::lineage::records::record_layer(tx, genesis, request.stack, 0, 0)?;
    init_stack(tx, request.stack, holder)?.ok_or(HistoryError::Integrity("LayerStack insertion"))
}

/// [`layer_stack`] for an Init whose own label `holder` registered: the
/// statement answers one row whether or not the stack exists, with the live
/// cell of that label first, and one no longer live refuses
/// ([`crate::gc::fence::held`]).
fn init_stack(
    tx: &Transaction<'_>,
    id: LayerStackId,
    holder: Option<[u8; 16]>,
) -> HistoryResult<Option<LayerStackRecord>> {
    let Some(holder) = holder else {
        return layer_stack(tx, id);
    };
    one(
        tx,
        INIT_HELD,
        params![holder.to_vec(), id.as_slice()],
        |row| {
            crate::gc::fence::held(row.cells.first().cloned())?;
            if stack_column(row, 1)?.is_none() {
                return Ok(None);
            }
            Some(stack_row_at(row, 1)).transpose()
        },
    )?
    .ok_or(HistoryError::Integrity("catalog row"))
}

/// The typed `NameTaken` state for a project name, live or deleted.
pub(crate) fn name_taken(
    tx: &Transaction<'_>,
    name: &HistoryName,
) -> HistoryResult<Option<NameTakenState>> {
    one(tx, STACK_NAME_TAKEN, [name.as_str()], |row| {
        let name = cell::<String>(row, 0)?;
        let deleted = cell::<i64>(row, 1)? != 0;
        let state = if deleted {
            HolderState::Deleted
        } else {
            HolderState::Live
        };
        Ok(NameTakenState::new(
            NameHolder::new(HolderKind::Project, name, state),
            NameSource::Store,
        ))
    })
}

/// Reads one stack by identity.
pub(crate) fn layer_stack(
    tx: &Transaction<'_>,
    id: LayerStackId,
) -> HistoryResult<Option<LayerStackRecord>> {
    one(tx, STACK_BY_ID, [id.as_slice()], stack_row)
}

/// [`layer_stack`] for a removal whose own label `holder` registered: the
/// statement reads that label first, and a row whose label is no longer live
/// refuses ([`crate::gc::fence::held_first`]).
pub(crate) fn layer_stack_at(
    tx: &Transaction<'_>,
    id: LayerStackId,
    holder: Option<[u8; 16]>,
) -> HistoryResult<Option<LayerStackRecord>> {
    let Some(holder) = holder else {
        return layer_stack(tx, id);
    };
    let mut rows = tx.query(STACK_BY_ID_HELD, params![holder.to_vec(), id.as_slice()])?;
    let Some(mut row) = rows.pop() else {
        return Ok(None);
    };
    if !rows.is_empty() {
        return Err(HistoryError::Integrity("catalog row count"));
    }
    crate::gc::fence::held_first(&mut row)?;
    Some(stack_row(&row)).transpose()
}

/// [`layer_stack`]'s read, for [`Transaction::ahead`].
pub(crate) fn ask_stack(id: LayerStackId) -> Asked {
    (STACK_BY_ID, params![id.as_slice()])
}

/// [`layer`]'s read, for [`Transaction::ahead`].
pub(crate) fn ask_layer(id: LayerId) -> Asked {
    (LAYER_BY_ID, params![id.as_slice()])
}

/// Reads one stack by its name, through the unique name index.
pub(crate) fn layer_stack_named(
    tx: &Transaction<'_>,
    name: &HistoryName,
) -> HistoryResult<Option<LayerStackRecord>> {
    let (key, params) = named_statement(name);
    one(tx, key, params, stack_row)
}

/// The statement [`layer_stack_named`] sends, and its parameters.
pub(crate) fn named_statement(name: &HistoryName) -> (&'static str, Vec<Param>) {
    (STACK_BY_NAME, params![name.as_str()])
}

/// Up to `count` publications from `head` along parents, in one statement:
/// PostgreSQL's [`layerfs_history::HistoryCatalog::publications`]. Main is
/// one line of Layers, each one higher than its parent. The rows carry their
/// height, so the order is checked here, not trusted to the fenced wrapper.
/// The window ends, with no error, at the first row that is not the Layer the
/// walk would read next: the caller reads that one itself. A row that is the
/// next one but fails to decode is that row's error.
pub(crate) fn publications(
    tx: &Transaction<'_>,
    head: LayerId,
    count: usize,
) -> HistoryResult<Vec<HistoryResult<Publication>>> {
    let count = i64::try_from(count).unwrap_or(i64::MAX);
    let mut rows = Vec::new();
    for row in tx.query(PUBLICATIONS, params![head.as_slice(), count])? {
        rows.push((cell::<i64>(&row, 10)?, row));
    }
    rows.sort_by_key(|(height, _)| std::cmp::Reverse(*height));
    let decode = |row: &Row| {
        let branch: Option<String> = cell(row, 8)?;
        let branch = branch.map(|name| HistoryName::new(&name)).transpose();
        Ok(Publication {
            record: layer_row(row)?,
            branch: branch.map_err(|_| HistoryError::Integrity("history name"))?,
            message: cell(row, 9)?,
        })
    };
    let (mut window, mut next) = (Vec::new(), Some(head));
    for (_, row) in &rows {
        match next {
            Some(id) if matches!(layer_column(row, 0), Ok(Some(found)) if found == id) => {}
            _ => break,
        }
        let publication: HistoryResult<Publication> = decode(row);
        next = publication.as_ref().ok().and_then(|p| p.record.parent);
        window.push(publication);
    }
    Ok(window)
}

/// Records a project.delete marker in one write transaction: the project's
/// epoch is bumped with the marker, and the marker is the commit point. A
/// hidden or absent stack, and a repeat, are Missing(LayerStack); a repeat
/// writes nothing, so it cannot bump the epoch twice. With `holder`, the
/// removal's own label, the read of the stack reads that label too
/// ([`layer_stack_at`]).
pub(crate) fn mark_stack_deleted(
    tx: &Transaction<'_>,
    stack: LayerStackId,
    deleted_ms: i64,
    holder: Option<[u8; 16]>,
) -> HistoryResult<()> {
    if layer_stack_at(tx, stack, holder)?.is_none() {
        return Err(HistoryError::Missing(Missing::LayerStack));
    }
    let bumped = tx
        .execute(BUMP_PROJECT_EPOCH, [stack.as_slice()])
        .map_err(sql)?;
    if bumped != 1 {
        return Err(HistoryError::Conflict("project epoch"));
    }
    let marked = tx
        .execute(INSERT_RETIRED, params![stack.as_slice(), deleted_ms])
        .map_err(sql)?;
    if marked == 0 {
        return Err(HistoryError::Missing(Missing::LayerStack));
    }
    Ok(())
}

/// The deleted_ms a project.delete marker recorded. The same-home retry
/// reads it by the stack id its intent recorded before the marker; a live or
/// absent stack has none.
pub(crate) fn stack_deleted_ms(
    tx: &Transaction<'_>,
    stack: LayerStackId,
) -> HistoryResult<Option<i64>> {
    one(tx, DELETED_MS, [stack.as_slice()], |row| {
        cell::<i64>(row, 0)
    })
}

/// Reads stacks in name order, one bounded page at a time.
pub(crate) fn layer_stacks(
    tx: &Transaction<'_>,
    catalog: CatalogId,
    incarnation: u64,
    key: &[u8; 32],
    page: &Page,
) -> HistoryResult<PageResult<LayerStackRecord>> {
    page.check()?;
    let capacity = query::capacity(page.limit, LayerStackRecord::MAXIMUM_ENCODED_BYTES)?;
    let window = capacity as i64 + 1;
    let context = Context {
        key,
        catalog,
        incarnation,
        range: Range::StackNames,
        subject: &[],
    };
    let after = match &page.cursor {
        None => None,
        Some(bytes) => {
            let cursor = query::decode(context, bytes)?;
            if !cursor.anchor.is_empty() {
                return Err(HistoryError::InvalidInput("page cursor anchor"));
            }
            Some(
                layer_stack(tx, LayerStackId::from_slice(&cursor.position)?)?
                    .ok_or(HistoryError::Integrity("page cursor position"))?
                    .name
                    .as_str()
                    .to_owned(),
            )
        }
    };
    let records = match after {
        Some(name) => many(tx, STACK_NEXT_PAGE, params![name, window], stack_row)?,
        None => many(tx, STACK_FIRST_PAGE, params![window], stack_row)?,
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

/// Reads one Layer by identity.
pub(crate) fn layer(tx: &Transaction<'_>, id: LayerId) -> HistoryResult<Option<LayerRecord>> {
    one(tx, LAYER_BY_ID, [id.as_slice()], layer_row)
}

/// Root recorded by one Layer.
pub(crate) fn layer_root(tx: &Transaction<'_>, id: LayerId) -> HistoryResult<ObjectId> {
    one(tx, LAYER_ROOT, [id.as_slice()], |row| {
        super::super::statement::rows::object(row, 0)
    })?
    .ok_or(HistoryError::Missing(Missing::Layer))
}

/// True when an existing row for this identity carries the same immutable fields.
pub(crate) fn verify_layer(tx: &Transaction<'_>, expected: &LayerRecord) -> HistoryResult<bool> {
    match layer(tx, expected.id)? {
        None => Ok(false),
        Some(stored) => {
            if stored.parent == expected.parent
                && stored.root == expected.root
                && stored.stack == expected.stack
                && stored.source_branch == expected.source_branch
                && stored.source_commit == expected.source_commit
                && stored.logical == expected.logical
                && stored.overwrote_count == expected.overwrote_count
            {
                Ok(true)
            } else {
                Err(HistoryError::Integrity("Layer provenance"))
            }
        }
    }
}

/// What [`add_layer`] reads when its request holds: the Commit is its
/// Branch's head and covers the expected head of the stack. Another case
/// asks something else after some of these, and reads on alone from there.
fn publish_reads(
    request: &AddLayerRequest,
    prepared_root: Option<ObjectId>,
    holder: Option<[u8; 16]>,
) -> Vec<Asked> {
    use super::super::lineage::records;
    let head = request.expected_stack_head;
    let mut reads = vec![
        ask_stack(request.stack),
        crate::gc::fence::ask_open(request.stack, holder),
        ask_stack(request.stack),
        super::branch::ask_branch(request.branch),
        super::commit::ask_commit(request.commit),
        (
            LAYER_BY_SOURCE,
            params![request.branch.as_slice(), request.commit.as_slice()],
        ),
        (LAYER_ROOT, params![head.as_slice()]),
        records::ask_layer_line(head),
        records::ask_commit_line(request.commit),
    ];
    match prepared_root {
        Some(root) => {
            let id = LayerId::derive(request.stack, Some(head), root);
            reads.extend(publish_checks(request, id));
        }
        None => reads.push(super::super::counters::position::ask_node_serial(
            request.commit.as_slice(),
        )),
    }
    reads
}

/// What [`revalidate_layer`] reads, in its order: [`publish_reads`] up to
/// the Layer published from the pair, and no read of the write half.
fn revalidate_reads(request: &AddLayerRequest) -> Vec<Asked> {
    use super::{branch::ask_branch, commit::ask_commit};
    vec![
        ask_stack(request.stack),
        crate::gc::fence::ask_open(request.stack, None),
        ask_stack(request.stack),
        ask_branch(request.branch),
        ask_commit(request.commit),
        (
            LAYER_BY_SOURCE,
            params![request.branch.as_slice(), request.commit.as_slice()],
        ),
    ]
}

/// A publication the caller found already stored: [`add_layer`]'s reads as
/// far as the Layer published from that pair, its provenance checked, and
/// `UpToDate`. The caller holds no label for a new Layer, so when none is
/// the pair's the answer is `Conflict` and the write half never runs.
pub(crate) fn revalidate_layer(
    tx: &Transaction<'_>,
    request: &AddLayerRequest,
) -> HistoryResult<AddLayerOutcome> {
    tx.ahead(|| revalidate_reads(request))?;
    let id = open(tx, request, None)?
        .published
        .ok_or(HistoryError::Conflict("published Layer"))?;
    Ok(AddLayerOutcome::UpToDate {
        layer: proven(tx, request, id)?,
    })
}

/// The last reads before Layer `id` is written: the serial of its source
/// Commit, and that no such Layer exists.
fn publish_checks(request: &AddLayerRequest, id: LayerId) -> Vec<Asked> {
    let serial = super::super::counters::position::ask_node_serial(request.commit.as_slice());
    vec![serial, ask_layer(id)]
}

/// What [`add_layer`] reads before it decides: the fence, the stack, the
/// Branch, its Commit, and the Layer already published from that pair.
struct Opened {
    fence: crate::gc::fence::Fence,
    stack: LayerStackRecord,
    branch: layerfs_history::BranchRecord,
    commit: CommitRecord,
    published: Option<LayerId>,
}

/// Spec 5: the fence opens before the Branch and Commit reads. The stack is
/// read once to refuse a missing project with `Missing`, then the fence, then
/// the stack is read again so a removal that committed in the window is
/// visible (its row is filtered) instead of the stale head being extended.
/// With `holder`, the caller's project label, the fence's opening read reads
/// that label too, and one no longer live is
/// [`crate::gc::fence::HOLDER_GONE`].
fn open(
    tx: &Transaction<'_>,
    request: &AddLayerRequest,
    holder: Option<[u8; 16]>,
) -> HistoryResult<Opened> {
    let _ = layer_stack(tx, request.stack)?.ok_or(HistoryError::Missing(Missing::LayerStack))?;
    let fence = crate::gc::fence::open(tx, request.stack, holder)?;
    let stack =
        layer_stack(tx, request.stack)?.ok_or(HistoryError::Missing(Missing::LayerStack))?;
    let branch =
        super::branch::branch(tx, request.branch)?.ok_or(HistoryError::Missing(Missing::Branch))?;
    if branch.stack != request.stack {
        return Err(HistoryError::Integrity("Branch ownership"));
    }
    let commit =
        super::commit::commit(tx, request.commit)?.ok_or(HistoryError::Missing(Missing::Commit))?;
    if commit.stack != request.stack {
        return Err(HistoryError::Integrity("Commit ownership"));
    }
    Ok(Opened {
        fence,
        stack,
        branch,
        commit,
        published: published_source(tx, request.branch, request.commit)?,
    })
}

/// The Layer `id` is the one published from `request`'s pair, or its
/// provenance is `Integrity`.
fn proven(tx: &Transaction<'_>, request: &AddLayerRequest, id: LayerId) -> HistoryResult<LayerId> {
    let stored = layer(tx, id)?.ok_or(HistoryError::Integrity("Layer provenance"))?;
    if stored.stack != request.stack
        || LayerId::derive(stored.stack, stored.parent, stored.root) != id
        || stored.source_branch != Some(request.branch)
        || stored.source_commit != Some(request.commit)
    {
        return Err(HistoryError::Integrity("Layer provenance"));
    }
    Ok(id)
}

/// Publishes a saved root as a new Layer against the expected stack head.
pub(crate) fn add_layer(
    tx: &Transaction<'_>,
    request: &AddLayerRequest,
    prepared_root: Option<ObjectId>,
    holder: Option<[u8; 16]>,
) -> HistoryResult<AddLayerOutcome> {
    // The reads of [`publish_reads`] run in this order on the server, in one
    // message or in one each.
    tx.ahead(|| publish_reads(request, prepared_root, holder))?;
    let opened = open(tx, request, holder)?;
    if let Some(id) = opened.published {
        return Ok(AddLayerOutcome::UpToDate {
            layer: proven(tx, request, id)?,
        });
    }
    let Opened {
        fence,
        stack,
        branch,
        commit,
        published: _,
    } = opened;
    let moved = || {
        HistoryError::HeadMoved(Box::new(MovedState {
            expected_head: Some(request.commit),
            actual_head: branch.head_commit,
            expected_base: request.expected_branch_base,
            actual_base: branch.base_layer,
        }))
    };
    // The Commit is the Branch's head or one its head holds: a Branch moved
    // to a history without it is `HeadMoved`.
    let held = match branch.head_commit {
        Some(head) => {
            use layerfs_history::NodeId::Commit;
            super::super::lineage::ancestry::is_ancestor(tx, Commit(request.commit), Commit(head))?
        }
        None => false,
    };
    if !held {
        return Err(moved());
    }
    if branch.base_layer != request.expected_branch_base {
        return Err(moved());
    }
    if commit.base_layer != branch.base_layer {
        return Err(HistoryError::BaseMismatch {
            commit_base: commit.base_layer,
            branch_base: branch.base_layer,
        });
    }
    if stack.head_layer != request.expected_stack_head {
        return Err(HistoryError::StackMoved {
            expected: request.expected_stack_head,
            actual: stack.head_layer,
        });
    }
    // Overwrite-only here: the new Layer sits on the stack head, whatever
    // main gained since the Branch's base. `branch.publish` refuses that
    // case before this call unless the caller passed `force` (#691).
    let root = prepared_root.unwrap_or(commit.root);
    if root == layer_root(tx, stack.head_layer)? {
        return Ok(AddLayerOutcome::NoChanges {
            head: stack.head_layer,
        });
    }
    // Skipped Layers are the chain above the newest one the Commit covers:
    // only their count is written, whatever lies between.
    let head = super::super::lineage::records::layer_line(tx, stack.head_layer)?.height;
    let source = super::super::lineage::records::commit_line(tx, request.commit)?;
    let covered = super::super::lineage::records::covered(tx, request.stack, head, &source)?;
    let layer = LayerRecord {
        overwrote_count: (head - covered) as u64,
        id: LayerId::derive(request.stack, Some(stack.head_layer), root),
        stack: request.stack,
        parent: Some(stack.head_layer),
        root,
        source_branch: Some(request.branch),
        source_commit: Some(request.commit),
        logical: commit.meta.statistics.logical,
    };
    // What a Commit that covers the head has read already ([`publish_reads`]).
    if source.newest < head {
        tx.ahead(|| publish_checks(request, layer.id))?;
    }
    // A Layer that republishes a Commit carries that Commit's serial.
    let serial = super::super::counters::position::node_serial(
        tx,
        layerfs_history::NodeId::Commit(commit.id),
    )?
    .unwrap_or(0);
    let advance = params![
        layer.id.as_slice(),
        request.stack.as_slice(),
        request.expected_stack_head.as_slice(),
    ];
    if !verify_layer(tx, &layer)? {
        use super::super::lineage::records;
        let row = params![
            layer.id.as_slice(),
            layer.stack.as_slice(),
            layer.parent.map(|parent| parent.to_bytes().to_vec()),
            layer.root.as_bytes().as_slice(),
            layer.source_branch.map(|id| id.to_bytes().to_vec()),
            layer.source_commit.map(|id| id.to_bytes().to_vec()),
            layer.logical as i64,
            // Overwritten Layers are addressed by height (`overwritten`);
            // only Layers published before #353 list them here.
            Vec::<u8>::new(),
            i64::try_from(serial).map_err(|_| HistoryError::Capacity("history serials"))?,
        ];
        let (height, overwrote) = (head + 1, head - covered);
        tx.ahead(|| {
            let line = records::ask_record_layer(layer.id, request.stack, height, overwrote);
            let mut asked = vec![(INSERT_LAYER, row.clone()), line];
            asked.extend(records::ask_absorb(&source));
            asked
        })?;
        tx.execute(INSERT_LAYER, row).map_err(sql)?;
        records::record_layer(tx, layer.id, request.stack, height, overwrote)?;
        let then = || vec![(ADVANCE_STACK, advance.clone()), fence.ask_confirm()];
        records::absorb(tx, request.stack, &source, height, then)?;
    }
    let advanced = tx.execute(ADVANCE_STACK, advance).map_err(sql)?;
    if advanced == 0 {
        let actual = one(tx, STACK_HEAD, [request.stack.as_slice()], |row| {
            cell::<Vec<u8>>(row, 0)
        })?
        .ok_or(HistoryError::Integrity("LayerStack head"))?;
        return Err(HistoryError::StackMoved {
            expected: request.expected_stack_head,
            actual: LayerId::from_slice(&actual)?,
        });
    }
    fence.confirm(tx)?;
    Ok(AddLayerOutcome::Added { layer })
}

pub(crate) fn published_source(
    tx: &Transaction<'_>,
    branch: layerfs_history::identity::BranchId,
    commit: layerfs_history::identity::CommitId,
) -> HistoryResult<Option<LayerId>> {
    one(
        tx,
        LAYER_BY_SOURCE,
        params![branch.as_slice(), commit.as_slice()],
        |row| {
            let bytes: Vec<u8> = cell(row, 0)?;
            LayerId::from_slice(&bytes)
        },
    )
}
