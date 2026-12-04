//! The one-at-a-time fallbacks behind the batched [`HistoryCatalog`] reads
//! (#274 WS3A, WS3C): a provider without array queries answers a batch with
//! one lookup per distinct key, in key order.
use super::contract::HistoryCatalog;
use crate::error::HistoryResult;
use crate::identity::NodeId;
use crate::records::BindingHint;
use std::collections::btree_map::Entry;
use std::collections::BTreeMap;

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
