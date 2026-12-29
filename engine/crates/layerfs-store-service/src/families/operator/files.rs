//! File revisions from persisted first-parent facts. No reconstructed UI history.
use super::super::args::{paging, text};
use super::cursor;
use crate::filesystem::cache::Cached;
use crate::history::rows::Rows;
use crate::{
    filesystem::{path::path as checked, root},
    lookup::{self as args, Answer},
    store::Store,
};
use layerfs_content::{filesystem::tree::entries::EntryFacts, ObjectId};
use layerfs_history::NodeId;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::sync::Arc;

/// A walk's parent side: the node and the path's entry there.
type Carried = Option<(NodeId, Option<EntryFacts>)>;

/// The path's entry at `node` (its `root`) and at its `parent`. The parent's
/// is kept in `carried`: it is the next node's own, read once (#818 H2).
#[allow(clippy::type_complexity)]
fn sides(
    reader: &Cached<'_>,
    rows: &mut Rows<'_>,
    carried: &mut Carried,
    node: NodeId,
    root: layerfs_content::ObjectId,
    parent: Option<NodeId>,
    path: &str,
) -> Result<(Option<EntryFacts>, Option<EntryFacts>), SdkRefusal> {
    let now = match carried.take() {
        Some((held, found)) if held == node => found,
        _ => reader.entry(root, path)?,
    };
    let before = match parent {
        Some(parent) => {
            let found = reader.entry(rows.record(parent)?.root(), path)?;
            *carried = Some((parent, found));
            found
        }
        None => None,
    };
    Ok((now, before))
}

pub fn history(store: &Arc<Store>, args: &SdkValue) -> Answer {
    let (stack, reader, snap) = super::super::args::snapshot(store, args)?;
    // Every version's objects through the call's caches (#818 H3).
    let cached = Cached::new(&reader)?;
    let path = checked(text(args, "path")?)?;
    let (limit, pos) = paging(args)?;
    let query = SdkValue::map([
        ("method", SdkValue::text("backend.store.fs.list_revisions")),
        ("snapshot", SdkValue::text(args::node_text(snap.node))),
        (
            "path",
            SdkValue::Bytes(ObjectId::for_bytes(path.as_bytes()).to_bytes().to_vec()),
        ),
    ]);
    let after = cursor::after(store, args, &query)?;
    let budget =
        crate::filesystem::text::window::BYTES.saturating_sub(cursor::reserve(&query, snap.node)?);
    let (mut rows, mut carried) = (Rows::new(store), None);
    let (mut next, effective_pos) = match after {
        Some(after_node) => {
            let rec = rows.record(after_node)?;
            let node_stack = match rec {
                layerfs_history::NodeRecord::Commit(c) => c.stack,
                layerfs_history::NodeRecord::Layer(l) => l.stack,
            };
            if node_stack != stack.id {
                return Err(args::refuse(
                    "NoSuchCommit",
                    "Commit is not in this project",
                    SdkValue::Null,
                ));
            }
            let (_, parent, _) = rows.revision(after_node)?;
            (parent, 0)
        }
        None => (Some(snap.node), pos),
    };
    let (mut seen, mut items, mut spent, mut more) = (0u64, Vec::new(), 0, false);
    let mut last_node: Option<NodeId> = None;
    while let Some(node) = next {
        let (root, parent, record) = rows.revision(node)?;
        let (now, before) = sides(&cached, &mut rows, &mut carried, node, root, parent, &path)?;
        next = parent;
        let same = match (now, before) {
            (None, None) => true,
            (Some(a), Some(b)) => {
                a.value.content_root == b.value.content_root && a.value.kind == b.value.kind
            }
            _ => false,
        };
        if same {
            continue;
        }
        if seen < effective_pos {
            seen += 1;
            continue;
        }
        if items.len() == limit {
            more = true;
            break;
        }
        let item = SdkValue::map([
            ("commit", SdkValue::text(args::node_text(node))),
            (
                "message",
                record.get("message").cloned().unwrap_or_default(),
            ),
            (
                "change",
                SdkValue::text(match (before, now) {
                    (None, _) => "Added",
                    (_, None) => "Removed",
                    _ => "Modified",
                }),
            ),
            (
                "size",
                now.map(|e| root::size_in(&cached, &e))
                    .transpose()?
                    .map_or(SdkValue::Null, |n| SdkValue::Int(n as i64)),
            ),
            (
                "object",
                now.map_or(SdkValue::Null, |e| {
                    SdkValue::text(args::hex(e.value.content_root.as_bytes()))
                }),
            ),
            ("newCanonical", SdkValue::Null),
            ("newStored", SdkValue::Null),
        ]);
        let cost = crate::filesystem::facts::value_bytes(&item) + 1;
        if !args::admit(items.len(), limit, spent, cost, budget, || {
            format!("revision {}", args::node_text(node))
        })? {
            more = true;
            break;
        }
        spent += cost;
        last_node = Some(node);
        items.push(item);
    }
    // A keyed page continues by `nextAfter` alone: its position is not a count.
    let next = args::next_page(pos, items.len(), more && after.is_none());
    let last = last_node.filter(|_| more).map(args::node_text);
    let next_after = cursor::next(store, query, last.as_deref())?;
    Ok(SdkValue::map([
        ("items", SdkValue::List(items)),
        ("hasMore", SdkValue::Bool(more)),
        ("nextPagePos", next),
        ("nextAfter", next_after),
    ]))
}

pub fn stats(store: &Arc<Store>, args: &SdkValue) -> Answer {
    let (_, reader, snap) = super::super::args::snapshot(store, args)?;
    let cached = Cached::new(&reader)?;
    let path = checked(text(args, "path")?)?;
    let current = root::entry(&reader, &snap.tree, &path)?;
    let size = current
        .map(|entry| root::size_in(&cached, &entry))
        .transpose()?;
    // The operator explicitly caps this diagnostic, never silently reports a total.
    let mut count = 0i64;
    let mut logical = 0u64;
    let mut next = Some(snap.node);
    let (mut rows, mut carried) = (Rows::new(store), None);
    while let Some(node) = next {
        let (root, parent, _) = rows.revision(node)?;
        let (now, before) = sides(&cached, &mut rows, &mut carried, node, root, parent, &path)?;
        next = parent;
        if now.map(|e| e.value.content_root) == before.map(|e| e.value.content_root) {
            continue;
        }
        count += 1;
        if let Some(e) = now {
            logical = logical.saturating_add(root::size_in(&cached, &e)?);
        }
        if count == 1000 {
            break;
        }
    }
    Ok(SdkValue::map([
        (
            "size",
            size.map_or(SdkValue::Null, |n| SdkValue::Int(n as i64)),
        ),
        ("revisions", SdkValue::Int(count)),
        ("revisionsMore", SdkValue::Bool(next.is_some())),
        (
            "logical",
            if next.is_some() {
                SdkValue::Null
            } else {
                SdkValue::Int(logical as i64)
            },
        ),
        ("canonical", SdkValue::Null),
        ("stored", SdkValue::Null),
        ("metadata", SdkValue::Null),
    ]))
}
