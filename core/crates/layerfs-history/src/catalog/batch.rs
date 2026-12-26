//! The one-at-a-time fallbacks behind the batched [`HistoryCatalog`] reads
//! (#274 WS3A, WS3C; #407): a provider without array queries answers a batch
//! with one lookup per distinct key, in key order, and one without first-parent
//! lineage walks the chain a node at a time.
use super::contract::{ChainRow, ContextTarget, HistoryCatalog, NodeRecord, ReadContext};
use crate::error::{HistoryError, HistoryResult, Missing};
use crate::identity::{CommitId, HistoryName, NodeId};
use crate::records::BindingHint;
use std::collections::btree_map::Entry;
use std::collections::BTreeMap;

/// [`HistoryCatalog::read_context`]'s default: the stack, the Branch and the
/// node's record, read one after another in that order, each read only when
/// the one before found its row. It reads neither the markers nor the
/// recorded Branch: the caller reads them where it always did, so a provider
/// without the one statement sends the same statements in the same order as
/// before, refusals included (#818 R5).
pub fn read_context_serial<C: HistoryCatalog + ?Sized>(
    catalog: &C,
    project: &HistoryName,
    target: &ContextTarget,
) -> HistoryResult<ReadContext> {
    let mut context = ReadContext::default();
    let Some(stack) = catalog.layer_stack_named(project)? else {
        return Ok(context);
    };
    let node = match target {
        ContextTarget::Main => NodeId::Layer(stack.head_layer),
        ContextTarget::Node(node) => *node,
        ContextTarget::Branch(name) => {
            let found = catalog.branch_named(stack.id, name)?;
            let Some(branch) = found else {
                context.stack = Some(stack);
                return Ok(context);
            };
            let node = branch
                .head_commit
                .map_or(NodeId::Layer(branch.base_layer), NodeId::Commit);
            context.branch = Some(branch);
            node
        }
    };
    context.stack = Some(stack);
    context.node = match node {
        NodeId::Commit(id) => catalog
            .commit(id)?
            .map(|record| NodeRecord::Commit(Box::new(record))),
        NodeId::Layer(id) => catalog.layer(id)?.map(NodeRecord::Layer),
    };
    Ok(context)
}

/// [`HistoryCatalog::first_parent_window`]'s default: from `head`, each
/// Commit's record and then its serial, then its first parent, until
/// `count` rows, a Commit without a row, or a Commit whose parent is its
/// base Layer. A row that fails ends the window with its error, so a caller
/// meets the failure only on reaching that row (#818 H4).
pub fn first_parent_window_serial<C: HistoryCatalog + ?Sized>(
    catalog: &C,
    head: CommitId,
    count: usize,
) -> HistoryResult<Vec<HistoryResult<ChainRow>>> {
    let mut rows = Vec::new();
    let mut next = Some(head);
    while let Some(id) = next.filter(|_| rows.len() < count) {
        let row = catalog.commit(id).and_then(|record| {
            let Some(record) = record else {
                return Ok(None);
            };
            let serial = match catalog.node_history_serial(NodeId::Commit(id)) {
                Ok(serial) => serial.unwrap_or(0),
                Err(crate::error::HistoryError::Unsupported(_)) => 0,
                Err(error) => return Err(error),
            };
            Ok(Some(ChainRow { record, serial }))
        });
        match row {
            Ok(None) => break,
            Ok(Some(row)) => {
                next = row.record.parent;
                rows.push(Ok(row));
            }
            Err(error) => {
                rows.push(Err(error));
                break;
            }
        }
    }
    Ok(rows)
}

/// [`HistoryCatalog::first_parent_within`]'s default: `commit`'s row is read
/// first, then from `head` each node is compared with `commit` before its row
/// is read, then its first parent, for `steps` nodes. True when one of them
/// is `commit`. A Commit read without a row is `Missing(Commit)`; a provider
/// that answers from lineage reads `head` and `commit` only.
pub fn first_parent_within_serial<C: HistoryCatalog + ?Sized>(
    catalog: &C,
    head: CommitId,
    commit: CommitId,
    steps: usize,
) -> HistoryResult<bool> {
    catalog
        .commit(commit)?
        .ok_or(HistoryError::Missing(Missing::Commit))?;
    let mut next = Some(head);
    for _ in 0..steps {
        let Some(id) = next else {
            return Ok(false);
        };
        if id == commit {
            return Ok(true);
        }
        next = catalog
            .commit(id)?
            .ok_or(HistoryError::Missing(Missing::Commit))?
            .parent;
    }
    Ok(false)
}

/// [`HistoryCatalog::bindings_of_many`] by one `bindings_of` per child.
pub(super) fn bindings_one_by_one<C: HistoryCatalog + ?Sized>(
    catalog: &C,
    children: &[u64],
) -> HistoryResult<BTreeMap<u64, Vec<BindingHint>>> {
    let mut out = BTreeMap::new();
    for &child in children {
        if let Entry::Vacant(slot) = out.entry(child) {
            slot.insert(catalog.bindings_of(child)?);
        }
    }
    Ok(out)
}

/// [`HistoryCatalog::node_roots`] by one Commit or Layer read per node;
/// missing nodes are omitted.
pub(super) fn node_roots_one_by_one<C: HistoryCatalog + ?Sized>(
    catalog: &C,
    nodes: &[NodeId],
) -> HistoryResult<BTreeMap<NodeId, layerfs_content::ObjectId>> {
    let mut out = BTreeMap::new();
    for &node in nodes {
        if out.contains_key(&node) {
            continue;
        }
        let root = match node {
            NodeId::Commit(id) => catalog.commit(id)?.map(|c| c.root),
            NodeId::Layer(id) => catalog.layer(id)?.map(|l| l.root),
        };
        if let Some(root) = root {
            out.insert(node, root);
        }
    }
    Ok(out)
}
