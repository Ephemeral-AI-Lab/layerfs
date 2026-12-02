//! One level or full (layerfs-project#227 §2.1, §3.1): the node, then its
//! children described (`more: true` on a child with children of its own),
//! or with `full` every level below; a list longer than 20 shows its first
//! 20 and `<kind>_count`. From `home/tree.rs`.
//!
//! A node is keyed by its kind word (`{ "sandbox": "dev", .. }`) and
//! carries `id`, then its fields as the records give them (link fields,
//! its kind's own fields, `state` and its companions). Its children are
//! lists named by kind (`machines`, `workers`, `sandboxes`, `store_reaches`,
//! `daemons`, `workspaces`, `stores`, `projects`, `buckets`). A list that
//! could not be read is null beside `<kind>_not_listed: true` (a daemon on
//! a worker machine whose worker answered `Busy` or `Unavailable` shows
//! `workspaces_not_listed: true`), never an error. The home, which has no
//! name, is shown as its lists alone.
use crate::node::children::Reader;
use crate::node::kind::{Id, Kind};
use crate::node::Node;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;

/// The most entries a list shows; a narrower `tree` call shows the rest.
pub const SHOWN: usize = 20;

/// The tree of `id`: one level, or every level with `full`; `NotFound`
/// when `id` is absent.
pub fn tree(home: &Path, id: &Id, full: bool) -> Result<SdkValue, SdkRefusal> {
    let reader = Reader::new(home);
    let node = reader.locate(id)?;
    Ok(expand(&reader, &node, full))
}

/// The node's key, `id` and fields.
fn head(node: &Node) -> Vec<(String, SdkValue)> {
    let mut fields = Vec::new();
    if node.id.kind != Kind::Home {
        fields.push(node.id.key());
        fields.push(("id".to_owned(), SdkValue::text(node.id.to_string())));
    }
    fields.extend(node.fields.iter().cloned());
    fields
}

fn not_listed(kind: Kind) -> (String, SdkValue) {
    (format!("{}_not_listed", kind.list()), SdkValue::Bool(true))
}

/// The node with its lists: each child described, or with `full` expanded
/// in turn.
fn expand(reader: &Reader<'_>, node: &Node, full: bool) -> SdkValue {
    let mut fields = head(node);
    let children = reader.children(node);
    for &kind in node.id.kind.children() {
        if children.not_listed.contains(&kind) {
            fields.push((kind.list().to_owned(), SdkValue::Null));
            fields.push(not_listed(kind));
            continue;
        }
        let of: Vec<&Node> = (children.nodes.iter())
            .filter(|child| child.id.kind == kind)
            .collect();
        let shown = (of.iter().take(SHOWN))
            .map(|child| match full {
                true => expand(reader, child, true),
                false => brief(reader, child),
            })
            .collect();
        fields.push((kind.list().to_owned(), SdkValue::List(shown)));
        if of.len() > SHOWN {
            let count = i64::try_from(of.len()).unwrap_or(i64::MAX);
            fields.push((format!("{}_count", kind.list()), SdkValue::Int(count)));
        }
    }
    SdkValue::Map(fields)
}

/// A child described: `more: true` when it has children of its own, and
/// `<kind>_not_listed: true` for a list of it that could not be read.
fn brief(reader: &Reader<'_>, node: &Node) -> SdkValue {
    let mut fields = head(node);
    if !node.id.kind.children().is_empty() {
        let children = reader.children(node);
        fields.extend(children.not_listed.iter().map(|kind| not_listed(*kind)));
        if !children.nodes.is_empty() {
            fields.push(("more".to_owned(), SdkValue::Bool(true)));
        }
    }
    SdkValue::Map(fields)
}
