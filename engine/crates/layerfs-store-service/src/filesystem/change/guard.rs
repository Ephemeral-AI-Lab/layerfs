//! The single-path guards of a file call. `create` refuses a write to a path
//! the head holds; `unchanged_since` (a Commit in the Branch's history)
//! refuses the call when a path it changes differs at the head from that
//! Commit. Both answer `Conflict` naming the paths, as a merge conflict does,
//! with `reason` `exists` or `changed`.
//!
//! Both are checked against the head the call's private Workspace bound to,
//! where `expected` is checked, and only there. A Commit that lands after
//! the bind merges with the call's change at its Commit, as a Workspace
//! Commit merges: a text file both changed merges line by line, a path a
//! `.lww` rule takes is overwritten, and only a merge `Conflict` (see
//! `ConflictKind`) refuses the call. So a concurrent writer of other lines
//! of the same text file is merged, and one that added the same bytes at a
//! `create` path is not refused.
use super::run::Change;
use crate::filesystem::root;
use crate::filesystem::tree::visibility::Visibility;
use crate::lookup::{self as args, node_text, refuse};
use crate::store::{Store, StorePorts};
use layerfs_content::compare::tree::{same_inode, same_metadata};
use layerfs_content::filesystem::tree::attribute::AttributeReadWork;
use layerfs_content::filesystem::tree::entries::{list_directory, EntryFacts, TreeTable};
use layerfs_content::filesystem::FilesystemRootId;
use layerfs_content::object::inode_leaf::{InodeKind, InodeValue};
use layerfs_content::ObjectId;
use layerfs_history::{LayerStackRecord, NodeId};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::sync::Arc;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// Paths a refusal's message names; its detail lists them all.
const NAMED: usize = 10;
/// Child serials one inode read takes while folders are compared.
const WINDOW: usize = 256;

/// The Commit `unchanged_since` names, resolved before any change.
pub struct Since {
    /// Its identity.
    pub node: NodeId,
    /// The root of the tree it records.
    pub root: ObjectId,
}

/// The Commit `text` (an id or a prefix of 8 or more characters) names, which
/// must be in the history of Branch `branch`, whose head is `head`.
pub fn since(
    store: &Arc<Store>,
    stack: &LayerStackRecord,
    branch: &str,
    text: &str,
    head: NodeId,
) -> Result<Since> {
    let saved = crate::history::resolve::commit(store, stack, text)?;
    let node = saved.node();
    let held = store
        .published(|history| history.is_ancestor(node, head))
        .map_err(args::published)?;
    if !held {
        return Err(refuse(
            "NotInHistory",
            format!(
                "{} is not in the history of Branch {branch}; give a Commit of this Branch",
                node_text(node)
            ),
            SdkValue::map([("since", SdkValue::text(node_text(node)))]),
        ));
    }
    Ok(Since {
        node,
        root: saved.root(),
    })
}

/// The paths `change` changes, each with whether everything under it counts
/// too (a folder removed, moved away or copied onto).
pub fn changed(change: &Change<'_>, paths: &mut Vec<(String, bool)>) {
    match change {
        Change::Write { path, .. }
        | Change::Streamed { path, .. }
        | Change::Edit { path, .. }
        | Change::Patch { path, .. }
        | Change::Mkdir { path, .. }
        | Change::Chmod { path, .. } => paths.push((path.clone(), false)),
        Change::Rm { path, recursive } => paths.push((path.clone(), *recursive)),
        Change::Cp { to, .. } => paths.push((to.clone(), true)),
        Change::Mv { from, to } => {
            paths.push((from.clone(), true));
            paths.push((to.clone(), true));
        }
    }
}

/// The paths named in a message: the first [`NAMED`], then how many more.
fn named(paths: &[String]) -> String {
    let mut text = paths
        .iter()
        .take(NAMED)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if paths.len() > NAMED {
        text.push_str(&format!(" and {} more", paths.len() - NAMED));
    }
    text
}

/// The `Conflict` of a guard: `paths` in the detail's `conflicts`, the head
/// as `head` (the caller's next `--expected` or `--unchanged-since`).
fn conflict(
    message: String,
    reason: &str,
    branch: &str,
    head: NodeId,
    paths: &[String],
    since: Option<NodeId>,
) -> SdkRefusal {
    let mut detail = vec![
        ("reason".to_owned(), SdkValue::text(reason)),
        ("branch".to_owned(), SdkValue::text(branch)),
        ("head".to_owned(), SdkValue::text(node_text(head))),
    ];
    detail.extend(since.map(|node| ("since".to_owned(), SdkValue::text(node_text(node)))));
    let listed = paths.iter().map(SdkValue::text).collect();
    detail.push(("conflicts".to_owned(), SdkValue::List(listed)));
    refuse("Conflict", message, SdkValue::Map(detail))
}

/// `create`'s refusal: `path` exists at the head of `branch`.
pub fn exists(path: &str, branch: &str, head: NodeId) -> SdkRefusal {
    let message =
        format!("{path} already exists at the head of Branch {branch}; nothing was committed");
    conflict(message, "exists", branch, head, &[path.to_owned()], None)
}

/// The trees the guard compares: the head's and the Commit's, read through
/// one reader, with the project's markers.
pub struct Sides<'a> {
    /// The project's object reader.
    pub reader: &'a StorePorts,
    /// The head's tree.
    pub head: &'a TreeTable,
    /// The head's markers and serial.
    pub visibility: &'a Visibility,
    /// The head's root.
    pub head_root: ObjectId,
}

/// Refuses `Conflict` when a path of `paths` differs at the head (`sides`)
/// from the Commit `since`; a path absent at both is unchanged.
pub fn unchanged(
    store: &Arc<Store>,
    sides: &Sides<'_>,
    since: &Since,
    branch: &str,
    head: NodeId,
    mut paths: Vec<(String, bool)>,
) -> Result<()> {
    if since.root == sides.head_root || paths.is_empty() {
        return Ok(());
    }
    paths.sort();
    // one row per path, deep when any change of it was
    paths.dedup_by(|later, kept| {
        let same = later.0 == kept.0;
        kept.1 |= same && later.1;
        same
    });
    let then =
        TreeTable::open(sides.reader, FilesystemRootId(since.root)).map_err(args::content)?;
    let serial = Visibility::node_serial(store, since.node)?;
    let mut differing = Vec::new();
    for (path, deep) in &paths {
        let now = visible(
            sides.reader,
            sides.head,
            path,
            sides.visibility.hidden(path),
        )?;
        let before = visible(
            sides.reader,
            &then,
            path,
            sides.visibility.hidden_at(path, serial),
        )?;
        if !same(sides.reader, sides.head, &then, now, before, *deep)? {
            differing.push(path.clone());
        }
    }
    if differing.is_empty() {
        return Ok(());
    }
    let message = format!(
        "{} changed on Branch {branch} since {}: {}; nothing was committed",
        match differing.len() {
            1 => "1 path".to_owned(),
            n => format!("{n} paths"),
        },
        node_text(since.node),
        named(&differing)
    );
    let refusal = conflict(
        message,
        "changed",
        branch,
        head,
        &differing,
        Some(since.node),
    );
    Err(refusal)
}

/// The entry at `path` in `tree` unless a marker hides it there. A name
/// below a file or a symlink is absent.
fn visible(
    reader: &StorePorts,
    tree: &TreeTable,
    path: &str,
    hidden: Option<u64>,
) -> Result<Option<EntryFacts>> {
    Ok(root::find(reader, tree, path)?.filter(|_| hidden.is_none()))
}

/// Whether two entries are the same: kind, content and metadata; a folder
/// changed only by what is in it is the same unless `deep`, which compares
/// everything under it too.
fn same(
    reader: &StorePorts,
    now: &TreeTable,
    then: &TreeTable,
    left: Option<EntryFacts>,
    right: Option<EntryFacts>,
    deep: bool,
) -> Result<bool> {
    let (left, right) = match (left, right) {
        (None, None) => return Ok(true),
        (Some(left), Some(right)) => (left.value, right.value),
        _ => return Ok(false),
    };
    let mut work = AttributeReadWork::default();
    let folders = left.kind == InodeKind::Directory && right.kind == InodeKind::Directory;
    if folders && !deep {
        let same = same_metadata(
            reader,
            left.kind,
            left.metadata_root,
            right.metadata_root,
            &mut work,
        );
        return same.map_err(args::content);
    }
    // folders whose listings are one object bind the same names to the same
    // serials, so their children are compared serial by serial
    let mut pending: Vec<(InodeValue, InodeValue)> = vec![(left, right)];
    while let Some((left, right)) = pending.pop() {
        if !same_inode(reader, &left, &right, &mut work).map_err(args::content)? {
            return Ok(false);
        }
        if left.kind != InodeKind::Directory {
            continue;
        }
        let mut serials = Vec::new();
        let listed = list_directory(reader, left.content_root, |_, serial| {
            serials.push(serial);
            Ok(true)
        });
        listed.map_err(args::content)?;
        for window in serials.chunks(WINDOW) {
            let lefts = now.values(reader, window).map_err(args::content)?;
            let rights = then.values(reader, window).map_err(args::content)?;
            for pair in lefts.into_iter().zip(rights) {
                match pair {
                    (Some(left), Some(right)) => pending.push((left, right)),
                    (None, None) => {}
                    _ => return Ok(false),
                }
            }
        }
    }
    Ok(true)
}
