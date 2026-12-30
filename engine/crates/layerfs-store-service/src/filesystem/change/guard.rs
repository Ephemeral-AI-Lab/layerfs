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
use crate::filesystem::tree::{visibility::Visibility, walk};
use crate::lookup::{self as args, node_text, refuse};
use crate::store::{Store, StorePorts};
use layerfs_content::compare::tree::{same_inode, same_metadata};
use layerfs_content::compare::{checked_bindings, Bindings, Memo};
use layerfs_content::filesystem::tree::attribute::AttributeReadWork;
use layerfs_content::filesystem::tree::entries::{list_directory, EntryFacts, TreeTable};
use layerfs_content::filesystem::{FilesystemRootId, PathName};
use layerfs_content::object::inode_leaf::{InodeKind, InodeValue};
use layerfs_content::{AuthenticatedObjects, ObjectId};
use layerfs_history::{LayerStackRecord, NodeId, RecentBindings};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_vfs::OverlayOperationRecords;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// Paths a refusal's message names; its detail lists them all.
const NAMED: usize = 10;
/// Child serials one inode read takes while folders are compared.
const WINDOW: usize = 256;
/// One operation-record key page, including when no spill is needed.
pub(super) const SERIALS: usize = 64;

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
pub fn changed<'a>(change: &'a Change<'_>, mut add: impl FnMut(&'a str, bool)) {
    match change {
        Change::Write { path, .. }
        | Change::Streamed { path, .. }
        | Change::Edit { path, .. }
        | Change::Patch { path, .. }
        | Change::Mkdir { path, .. }
        | Change::Chmod { path, .. } => add(path, false),
        Change::Rm { path, recursive } => add(path, *recursive),
        Change::Cp { to, .. } => add(to, true),
        Change::Mv { from, to } => {
            add(from, true);
            add(to, true);
        }
    }
}

/// The paths named in a message: the first [`NAMED`], then how many more.
fn named(paths: &[&str]) -> String {
    let mut text = paths[..paths.len().min(NAMED)].join(", ");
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
    paths: &[&str],
    since: Option<NodeId>,
) -> SdkRefusal {
    let mut detail = vec![
        ("reason".to_owned(), SdkValue::text(reason)),
        ("branch".to_owned(), SdkValue::text(branch)),
        ("head".to_owned(), SdkValue::text(node_text(head))),
    ];
    detail.extend(since.map(|node| ("since".to_owned(), SdkValue::text(node_text(node)))));
    let listed = paths.iter().copied().map(SdkValue::text).collect();
    detail.push(("conflicts".to_owned(), SdkValue::List(listed)));
    refuse("Conflict", message, SdkValue::Map(detail))
}

/// `create`'s refusal: `path` exists at the head of `branch`.
pub fn exists(path: &str, branch: &str, head: NodeId) -> SdkRefusal {
    let message =
        format!("{path} already exists at the head of Branch {branch}; nothing was committed");
    conflict(message, "exists", branch, head, &[path], None)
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
    /// Shared files updated in place by the call.
    pub linked: &'a BTreeSet<u64>,
    /// Further serials in the private overlay, sealed before this comparison.
    pub overflow: Option<(
        &'a crate::OwnerClient,
        layerfs_overlay::IndexedOperationRecordScope,
    )>,
}

impl Sides<'_> {
    /// A page is owned by the caller, so no overlay lock covers a Store read.
    fn windows(&self, mut visit: impl FnMut(&BTreeSet<u64>) -> Result<()>) -> Result<()> {
        debug_assert!(self.linked.len() <= SERIALS);
        visit(self.linked)?;
        let Some((overlay, scope)) = self.overflow else {
            return Ok(());
        };
        let kind = super::recursive::link_key(0).kind;
        let mut after = None;
        loop {
            let keys = overlay
                .operation_record_keys_after(scope, kind, after)
                .map_err(super::mutation::failure)?
                .value;
            if keys.is_empty() {
                return Ok(());
            }
            debug_assert!(keys.len() <= SERIALS);
            after = keys.last().copied();
            let mut ids = BTreeSet::new();
            for key in &keys {
                ids.insert(u64::from_be_bytes(
                    key[..8].try_into().map_err(args::failed)?,
                ));
            }
            visit(&ids)?;
            if keys.len() < SERIALS {
                return Ok(());
            }
        }
    }
}

/// Find the shared files and their ancestors at the bound head. Recent names are hints only.
/// Keep at most one window of names across all levels. An incomplete or
/// larger set takes the streaming walk instead.
fn linked_bindings(
    store: &Store,
    sides: &Sides<'_>,
    reader: &dyn AuthenticatedObjects,
) -> Result<Option<Bindings>> {
    let mut budget = WINDOW;
    let root = sides.head.root_serial();
    let mut known = Bindings::new();
    let mut wanted = sides.linked.clone();
    while !wanted.is_empty() {
        let ids: Vec<_> = wanted.iter().copied().collect();
        let mut hints = store
            .published(|history| history.recent_bindings(&ids, &mut RecentBindings::default()))
            .map_err(args::published)?;
        let Some(left) = budget.checked_sub(hints.values().map(Vec::len).sum()) else {
            return Ok(None);
        };
        budget = left;
        let recorded = ids.into_iter().map(|id| {
            let names = hints
                .remove(&id)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|row| Some((row.parent, PathName::from_bytes(&row.name).ok()?)));
            (id, names.collect())
        });
        let (found, left) =
            checked_bindings(reader, sides.head, recorded.collect()).map_err(args::content)?;
        if !left.is_empty() {
            return Ok(None);
        }
        wanted = found
            .values()
            .flatten()
            .map(|(parent, _)| *parent)
            .filter(|p| *p != root && !known.contains_key(p) && !found.contains_key(p))
            .collect();
        known.extend(found);
    }
    Ok(Some(known))
}

/// Add a window of visible names unless the snapshots prove them equal.
/// False means the caller must stream the names from the bound tree.
fn linked_paths(
    store: &Store,
    sides: &Sides<'_>,
    reader: &dyn AuthenticatedObjects,
    then: &TreeTable,
    paths: &mut Vec<String>,
) -> Result<bool> {
    let root = sides.head.root_serial();
    let Some(known) = linked_bindings(store, sides, reader)? else {
        return Ok(false);
    };
    // Check each shared file once in this window. A match needs
    // the same bindings all the way to the root, including moved folders.
    // Anything less goes through the ordinary path comparison below.
    let files: Vec<_> = sides.linked.iter().copied().collect();
    let unchanged = root == then.root_serial()
        && sides.head.values(reader, &files).map_err(args::content)?
            == then.values(reader, &files).map_err(args::content)?
        && {
            let (before, _) =
                checked_bindings(reader, then, known.clone()).map_err(args::content)?;
            before == known
        };
    for serial in sides.linked {
        for (parent, name) in &known[serial] {
            let mut names = vec![name.as_str()];
            let mut at = *parent;
            while at != root {
                let [(above, folder)] = known[&at].as_slice() else {
                    return Err(args::failed("expected one parent directory binding"));
                };
                if names.len() > known.len() {
                    return Err(args::failed("cycle in directory bindings"));
                }
                names.push(folder.as_str());
                at = *above;
            }
            names.reverse();
            let path = format!("/{}", names.join("/"));
            let frontier = sides.visibility.hidden_at(&path, 0);
            if (!unchanged || frontier.is_some())
                && frontier.is_none_or(|f| f < sides.visibility.serial())
            {
                paths.push(path);
            }
        }
    }
    Ok(true)
}

/// Count references at the bound head before walking. A file made in this
/// call has no entry there. For a saved file, exhausting the namespace with
/// outstanding references is an invalid tree, even if no name was seen.
fn walk_links(
    reader: &dyn AuthenticatedObjects,
    bound: &root::Snap,
    linked: &BTreeSet<u64>,
    mut visit: impl FnMut(&str, EntryFacts) -> Result<()>,
) -> Result<()> {
    let ids: Vec<_> = linked.iter().copied().collect();
    let values = bound.tree.values(reader, &ids).map_err(args::content)?;
    let mut left: BTreeMap<_, _> = ids
        .into_iter()
        .zip(values)
        .filter_map(|(id, value)| Some((id, value?.namespace_ref_count)))
        .collect();
    debug_assert!(left.len() <= SERIALS);
    if left.is_empty() {
        return Ok(());
    }
    let invalid = || {
        args::content(layerfs_content::ContentError::InvalidRecord(
            "inode reference count",
        ))
    };
    walk::walk_within(reader, bound, "/", None, |path, entry| {
        if let Some(count) = left.get_mut(&entry.serial) {
            *count = count.checked_sub(1).ok_or_else(invalid)?;
            if *count == 0 {
                left.remove(&entry.serial);
            }
            visit(path, entry)?;
        }
        Ok(!left.is_empty())
    })?;
    if !left.is_empty() {
        return Err(invalid());
    }
    Ok(())
}

/// Refuses `Conflict` when a path of `paths` differs at the head (`sides`)
/// from the Commit `since`; a path absent at both is unchanged.
pub fn unchanged(
    store: &Arc<Store>,
    sides: &Sides<'_>,
    since: &Since,
    branch: &str,
    head: NodeId,
    mut paths: Vec<(std::borrow::Cow<'_, str>, bool)>,
) -> Result<()> {
    if since.root == sides.head_root || paths.is_empty() {
        return Ok(());
    }
    let memo;
    let reader: &dyn AuthenticatedObjects = if sides.linked.is_empty() {
        sides.reader
    } else {
        memo = Memo::new(sides.reader);
        &memo
    };
    let then = TreeTable::open(reader, FilesystemRootId(since.root)).map_err(args::content)?;
    let serial = Visibility::node_serial(store, since.node)?;
    paths.sort_unstable();
    // one row per path, deep when any change of it was
    paths.dedup_by(|later, kept| {
        let same = later.0 == kept.0;
        kept.1 |= same && later.1;
        same
    });
    let mut differing = Vec::new();
    // Only reuse a parent in the same immutable tree. Resolve each path in
    // order so a later lookup cannot mask an earlier comparison failure.
    let mut parents = None;
    for (path, deep) in &paths {
        // A single marker frontier governs both snapshots. Still resolve
        // hidden paths so corruption wins over a later comparison failure.
        let frontier = sides.visibility.hidden_at(path, 0);
        let [now, before] = root::find_siblings(reader, [sides.head, &then], path, &mut parents)?;
        let now = now.filter(|_| frontier.is_none_or(|f| f < sides.visibility.serial()));
        let before = before.filter(|_| frontier.is_none_or(|f| f < serial));
        if !same(reader, sides.head, &then, now, before, *deep)? {
            differing.push(std::borrow::Cow::Borrowed(path.as_ref()));
        }
    }
    if !sides.linked.is_empty() {
        let bound = root::Snap {
            kind: root::Kind::Branch,
            label: branch.to_owned(),
            node: head,
            root: sides.head_root,
            tree: *sides.head,
            serial: sides.visibility.serial(),
        };
        sides.windows(|linked| {
            let window = Sides {
                linked,
                overflow: None,
                ..*sides
            };
            let mut names = Vec::new();
            let mut compare = |path: &str, entry: EntryFacts| {
                let frontier = sides.visibility.hidden_at(path, 0);
                if frontier.is_none_or(|f| f < bound.serial) {
                    let before = root::find(reader, &then, path)?
                        .filter(|_| frontier.is_none_or(|f| f < serial));
                    if !same(reader, sides.head, &then, Some(entry), before, false)? {
                        differing.push(std::borrow::Cow::Owned(path.to_owned()));
                    }
                }
                Ok(())
            };
            if linked_paths(store, &window, reader, &then, &mut names)? {
                for path in names {
                    compare(&path, root::existing(reader, &bound, &path)?)?;
                }
                Ok(())
            } else {
                walk_links(reader, &bound, linked, compare)
            }
        })?;
        differing.sort_unstable();
        differing.dedup();
    }
    if differing.is_empty() {
        return Ok(());
    }
    let differing: Vec<_> = differing.iter().map(|path| path.as_ref()).collect();
    let message = format!(
        "{} changed on Branch {branch} since {}: {}; nothing was committed",
        match differing.len() {
            1 => "1 path".to_owned(),
            n => format!("{n} paths"),
        },
        node_text(since.node),
        named(&differing)
    );
    Err(conflict(
        message,
        "changed",
        branch,
        head,
        &differing,
        Some(since.node),
    ))
}

/// Whether two entries are the same: kind, content and metadata; a folder
/// changed only by what is in it is the same unless `deep`, which compares
/// everything under it too.
fn same(
    reader: &dyn AuthenticatedObjects,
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
    if !folders {
        return same_inode(reader, &left, &right, &mut work).map_err(args::content);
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
