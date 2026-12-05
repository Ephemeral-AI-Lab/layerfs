//! Publication counters and Init's recorded totals; diagnostics never scan the object catalog.
use super::super::args::{paging, stack, text};
use super::cursor;
use crate::{
    history::branch,
    lookup::{self as args, Answer},
    store::Store,
};
use layerfs_history::NodeId;
use layerfs_protocol::sdk::SdkValue;
use std::sync::Arc;

pub fn stats(store: &Arc<Store>) -> Answer {
    let value = store.history().statistics().map_err(args::history)?;
    let ratio = |n: u64, d: u64| {
        if d == 0 {
            SdkValue::Null
        } else {
            SdkValue::text(format!("{:.6}", n as f64 / d as f64))
        }
    };
    Ok(SdkValue::map([
        ("logical", SdkValue::Int(value.logical as i64)),
        ("canonical", SdkValue::Int(value.canonical as i64)),
        ("stored", SdkValue::Int(value.stored as i64)),
        ("metadata", SdkValue::Int(value.metadata as i64)),
        ("file", SdkValue::Int(value.file as i64)),
        ("free", SdkValue::Int(value.free as i64)),
        ("dedupe", ratio(value.logical, value.canonical)),
        ("compression", ratio(value.canonical, value.stored)),
        (
            "init",
            value.init.map_or(SdkValue::Null, |init| {
                SdkValue::map([
                    ("entries", SdkValue::Int(init.entries as i64)),
                    ("files", SdkValue::Int(init.files as i64)),
                    ("bytes", SdkValue::Int(init.bytes as i64)),
                    ("canonical", SdkValue::Int(init.canonical as i64)),
                    ("stored", SdkValue::Int(init.stored as i64)),
                    ("metadata", SdkValue::Int(init.metadata as i64)),
                    ("millis", SdkValue::Int(init.millis as i64)),
                ])
            }),
        ),
    ]))
}

pub fn commits(store: &Arc<Store>, args: &SdkValue) -> Answer {
    let stack = stack(store, args)?;
    let named = args::branch(store, &stack, text(args, "branch")?)?;
    let (limit, pos) = paging(args)?;
    let query = SdkValue::map([
        (
            "method",
            SdkValue::text("backend.store.branch.list_commit_storage"),
        ),
        ("branch", SdkValue::text(args::hex(named.id.as_slice()))),
        (
            "head",
            SdkValue::opt_text(
                named
                    .head_commit
                    .map(|id| args::node_text(NodeId::Commit(id))),
            ),
        ),
    ]);
    let after = match cursor::after(store, args, &query)? {
        None => None,
        Some(NodeId::Commit(id)) => Some(id),
        Some(NodeId::Layer(_)) => return Err(args::invalid("after must name a Commit position")),
    };
    let budget = match named.head_commit {
        Some(head) => crate::filesystem::text::window::BYTES
            .saturating_sub(cursor::reserve(&query, NodeId::Commit(head))?),
        None => crate::filesystem::text::window::BYTES,
    };
    // Each item is charged as it is answered here, not as the whole Commit.
    let value = branch::list_commits(store, &named, (limit, pos), after, budget, |record| {
        let counted = &record.meta.statistics;
        SdkValue::map([
            ("commit", SdkValue::text(args::hex(record.id.as_slice()))),
            ("logical", SdkValue::Int(counted.logical as i64)),
            ("newCanonical", SdkValue::Int(counted.new_canonical as i64)),
            ("newStored", SdkValue::Int(counted.new_stored as i64)),
            ("newMetadata", SdkValue::Int(counted.new_metadata as i64)),
        ])
    })?;
    Ok(SdkValue::map([
        ("items", value.get("items").cloned().unwrap_or_default()),
        ("hasMore", SdkValue::Bool(value.get_bool("hasMore"))),
        (
            "nextPagePos",
            value.get("nextPagePos").cloned().unwrap_or_default(),
        ),
        (
            "nextAfter",
            cursor::next(store, query, value.get_text("nextAfter"))?,
        ),
    ]))
}

/// `backend.store.project.list_overwritten({ layer, pageSize?, pagePos? })`: the Layers a
/// publication overwrote, newest first, one page.
pub fn overwritten(store: &Arc<Store>, args: &SdkValue) -> Answer {
    stack(store, args)?;
    let layer = match args::node(text(args, "layer")?)? {
        NodeId::Layer(layer) => layer,
        NodeId::Commit(_) => return Err(args::invalid("overwritten takes a Layer")),
    };
    let (limit, pos) = paging(args)?;
    let (items, more) = branch::overwritten(store, layer, pos, limit)?;
    let next = args::next_page(pos, items.len(), more);
    Ok(SdkValue::map([
        ("items", SdkValue::List(items)),
        ("hasMore", SdkValue::Bool(more)),
        ("nextPagePos", next),
    ]))
}
