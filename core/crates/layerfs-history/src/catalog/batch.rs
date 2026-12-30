//! Bounded binding writes and the one-at-a-time fallbacks for catalog reads
//! (#274 WS3A, WS3C, #818 H4): a provider without array queries answers a
//! batch with one lookup per distinct key, in key order, and a window with
//! one per row.
use super::contract::{ChainRow, HistoryCatalog};
use crate::error::{HistoryError, HistoryResult};
use crate::identity::{CommitId, NodeId};
use crate::records::BindingHint;
use layerfs_content::{ContentError, ContentResult, PathName};
use std::collections::btree_map::Entry;
use std::collections::BTreeMap;

/// Records bindings in walk order, returning the number of rows written.
/// Each write carries at most `batch` rows.
/// The walk must stop on visitor error. A rejected batch returns the recorder's
/// error, and only a successful walk writes the final partial batch.
///
/// # Panics
/// Panics if `batch` is zero.
pub fn write_bindings<E>(
    batch: usize,
    mut record: impl FnMut(&[BindingHint]) -> Result<(), E>,
    walk: impl FnOnce(&mut dyn FnMut(u64, u64, &PathName) -> ContentResult<()>) -> Result<(), E>,
) -> Result<u64, E> {
    assert!(batch > 0);
    let (mut rows, mut recorded, mut failure) = (Vec::new(), 0, None);
    let walked = walk(&mut |child, parent, name| {
        rows.push(BindingHint {
            child,
            parent,
            name: name.as_bytes().to_vec(),
        });
        if rows.len() == batch {
            if let Err(error) = record(&rows) {
                failure = Some(error);
                return Err(ContentError::OutputRejected);
            }
            recorded += rows.len() as u64;
            rows.clear();
        }
        Ok(())
    });
    if let Some(error) = failure {
        return Err(error);
    }
    walked?;
    if !rows.is_empty() {
        record(&rows)?;
        recorded += rows.len() as u64;
    }
    Ok(recorded)
}

/// Recorded bindings by the inode serial they bind.
pub type RecordedBindings = BTreeMap<u64, Vec<BindingHint>>;

/// How far a read of recorded bindings has come that takes them in parts,
/// the newest first ([`HistoryCatalog::recent_bindings`]).
#[derive(Clone, Debug, Default)]
pub struct RecentBindings {
    /// Parts read.
    pub parts: u32,
    /// The provider's groups of serials that have older bindings left, each
    /// with the block of it that the next part starts below.
    pub older: BTreeMap<i64, i64>,
}

impl RecentBindings {
    /// Whether every recorded binding was read.
    pub fn ended(&self) -> bool {
        self.parts > 0 && self.older.is_empty()
    }
}

/// [`HistoryCatalog::recent_bindings`] in one part.
pub(super) fn bindings_at_once<C: HistoryCatalog + ?Sized>(
    catalog: &C,
    children: &[u64],
    read: &mut RecentBindings,
) -> HistoryResult<RecordedBindings> {
    read.parts += 1;
    catalog.bindings_of_many(children)
}

/// [`HistoryCatalog::bindings_of_many`] by one `bindings_of` per child.
pub(super) fn bindings_one_by_one<C: HistoryCatalog + ?Sized>(
    catalog: &C,
    children: &[u64],
) -> HistoryResult<RecordedBindings> {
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
                Err(HistoryError::Unsupported(_)) => 0,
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
