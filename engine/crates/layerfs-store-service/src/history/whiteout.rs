//! Whiteout materialization for `project.hide_path` (§4.3).
//!
//! A marker hides an entry at a node at or below its frontier. A tree built
//! from such a node must record the *absence* explicitly, because the new
//! node is above the frontier and the read filter no longer hides the
//! inherited entry. This module derives that tree:
//!
//! - [`derive_root`] removes every path the marker hides at `node`; a merge
//!   applies it to its base and to each side before the three-way merge, so a
//!   side's hidden content is absent there and a post-frontier re-creation is
//!   an ordinary addition that wins.
//! - [`materialize_commit`] compares the bound base with the candidate a
//!   Commit constructed and removes only entries the candidate inherited
//!   unchanged (same inode serial and value); a re-created path keeps its new
//!   inode and stays visible.
//! - [`BoundWorkspace::materialize_removals`] writes the whiteout into a
//!   mounted Workspace's overlay, so its view hides the path and a one-shot
//!   `write`/`rm`/`mv`/`cp` sees the same absence the committed tree has.
//!
//! A merge that cannot materialize a whiteout refuses `Removed` with
//! `{paths: [{path, frontier_serial}]}` (§4.3): a marker that names no valid
//! tree path, or a path the derivation left in place, is listed as a full
//! element sorted by normalized path bytes instead of being left visible.

use crate::filesystem::change::mutation::Mutation;
use crate::store::{BoundWorkspace, CommitError, PortError, Store, StorePorts};
use layerfs_content::compare::same_value;
use layerfs_content::filesystem::tree::entries::join;
use layerfs_content::filesystem::tree::entries::{list_directory, EntryFacts, TreeTable};
use layerfs_content::filesystem::{
    update_filesystem_backed, DirectoryUpdate, FilesystemInput, FilesystemObjects,
    FilesystemResources, FilesystemRootId, PathName,
};
use layerfs_content::object::inode_leaf::InodeKind;
use layerfs_content::{AuthenticatedObjects, ContentError};
use layerfs_history::catalog::path::governs;
use layerfs_history::error::{RemovedPath, RemovedState};
use layerfs_history::{BranchSnapshot, HistoryError, LayerStackId, NodeId, PathRemovalRecord};
use layerfs_protocol::sdk::SdkRefusal;
use layerfs_storage::port::PersistenceError;
use layerfs_storage::{Save, StorageError};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Why a derived tree could not be built.
#[derive(Debug)]
pub enum RemovalError {
    /// The marker or position lookup was refused.
    History(HistoryError),
    /// The Store reader was refused.
    Ports(Arc<PortError>),
    /// The tree update was refused.
    Content(ContentError),
    /// A read or a write of the tree update's Save failed: what it kept.
    Storage(StorageError),
    /// The tree update's records failed (`Store::merge_records`).
    Records(PersistenceError),
    /// The marker names an entry this tree cannot whiteout: a path that is
    /// not a valid tree path, or one the derivation left in place. A merge
    /// refuses with `Removed` and the full elements (§4.3).
    Unmaterializable(Vec<RemovedPath>),
}

impl From<ContentError> for RemovalError {
    fn from(error: ContentError) -> Self {
        Self::Content(error)
    }
}

impl RemovalError {
    /// The cause `save` kept, when that is what ended the tree update.
    fn with_save(self, save: &Save<'_>) -> Self {
        match self {
            Self::Content(_) => save.take_failure().map_or(self, Self::Storage),
            _ => self,
        }
    }
}

/// The refusal a materialization failure is to a public call.
pub fn refusal(error: RemovalError) -> SdkRefusal {
    match error {
        RemovalError::History(error) => crate::lookup::history(error),
        RemovalError::Ports(error) => crate::lookup::failed(error),
        RemovalError::Content(error) => crate::lookup::content(error),
        RemovalError::Storage(error) => crate::lookup::storage_failure(error),
        RemovalError::Records(error) => crate::lookup::merge_failure(error),
        RemovalError::Unmaterializable(paths) => {
            crate::lookup::history(HistoryError::Removed(Box::new(RemovedState::new(paths))))
        }
    }
}

/// The refusal a materialization failure is to a Commit.
pub fn commit_error(error: RemovalError) -> CommitError {
    match error {
        RemovalError::History(error) => CommitError::History(error),
        RemovalError::Ports(provider) => CommitError::Content {
            error: ContentError::ProviderFailure {
                what: "path removal markers",
            },
            provider: Some(provider),
        },
        RemovalError::Content(error) => CommitError::Content {
            error,
            provider: None,
        },
        RemovalError::Storage(error) => CommitError::Storage(error),
        RemovalError::Records(error) => CommitError::Storage(error.into()),
        RemovalError::Unmaterializable(paths) => {
            CommitError::History(HistoryError::Removed(Box::new(RemovedState::new(paths))))
        }
    }
}

/// The node a Branch snapshot's effective tree belongs to.
pub fn node_of(snapshot: &BranchSnapshot) -> NodeId {
    snapshot
        .branch
        .head_commit
        .map(NodeId::Commit)
        .unwrap_or(NodeId::Layer(snapshot.branch.base_layer))
}

/// A node's `history_serial` with its stack's markers
/// ([`layerfs_history::HistoryCatalog::node_path_removals`]), read in one
/// statement; none for an absent node or a provider that keeps no markers.
pub(crate) type NodeRemovals = Option<(u64, Vec<PathRemovalRecord>)>;

/// The whiteout facts of one node a mounted Workspace knows without a read.
///
/// They hold while its mount admission is registered: every marker write
/// (`project.hide_path`, `branch.remove`, `project.delete`) scans the
/// project's live intents in its own write transaction, after its locks, and
/// refuses `MountsActive` (persistence `admission/removal.rs`,
/// `gc_intent_all_project`), and markers are deleted only with their
/// project's stack. So the markers read at mount stay the markers of the
/// bound node, and a Commit this Workspace published hides nothing: a
/// marker's frontier is the Store high-water read in its own transaction,
/// below the serial of any Commit published after it.
///
/// Kept only while they charge at most [`KEPT_REMOVAL_BYTES`]; a bound node
/// with more is not kept, and each Commit reads its markers again on the
/// control reader, as before #768.
pub(crate) struct KnownRemovals {
    node: NodeId,
    found: NodeRemovals,
}

/// Bytes of one node's markers a mounted Workspace keeps ([`KnownRemovals`]),
/// each marker charged its path bytes and its record (`PathRemovalRecord`).
///
/// Owner: one bound Workspace. Bound: this many bytes, one node's markers at
/// a time; a set over it is not kept at all. Live multiplicity: one per
/// mounted Workspace with a registered mount admission. Lifetime: until its
/// next Commit or a materialization replaces it, or the Workspace closes.
/// Release: replaced or dropped with the Workspace. 256 KiB is half the
/// published-value bound a Commit's Storage handle already keeps
/// (`layerfs_storage::policy::POOLED_VALUE_CACHE_BYTES`): about 2,600 markers
/// of 60-byte paths, and at least 63 of the longest paths
/// (`layerfs_history::catalog::path::MAXIMUM_PATH_BYTES`). A larger set costs each
/// Commit the control read it had before #768 and never correctness.
pub const KEPT_REMOVAL_BYTES: usize = 256 * 1024;

/// What `found` charges against [`KEPT_REMOVAL_BYTES`].
fn charge(found: &NodeRemovals) -> usize {
    found.as_ref().map_or(0, |(_, markers)| {
        markers
            .iter()
            .map(|marker| marker.path.len() + std::mem::size_of::<PathRemovalRecord>())
            .sum()
    })
}

/// The answer of one [`NodeRemovals`] read: a provider without the marker
/// reads sees none; any other failure refuses.
fn removals(read: Result<NodeRemovals, Arc<PortError>>) -> Result<NodeRemovals, RemovalError> {
    match read {
        Ok(found) => Ok(found),
        Err(error)
            if matches!(
                error.as_ref(),
                PortError::History(HistoryError::Unsupported(_))
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(RemovalError::Ports(error)),
    }
}

/// Maximum governing ancestor. Sorted inputs are unique and the caller
/// handles the exact match; a sibling like a! can sit between a and a/b.
/// Scan small or unordered sets directly, also for long paths where searching
/// every slash could cost more than checking the available records.
fn governing<T>(
    rows: &[T],
    path: &[u8],
    ordered: bool,
    fields: impl Fn(&T) -> (&[u8], u64),
) -> Option<u64> {
    let slashes = path.iter().enumerate().filter(|(_, byte)| **byte == b'/');
    if !ordered
        || rows.len() <= 8
        || slashes.clone().count() > rows.len() / rows.len().ilog2() as usize
    {
        return rows
            .iter()
            .map(fields)
            .filter(|(key, _)| governs(key, path))
            .map(|(_, frontier)| frontier)
            .max();
    }
    let mut best = None;
    for (end, _) in slashes {
        if let Ok(at) = rows.binary_search_by(|row| fields(row).0.cmp(&path[..end])) {
            best = best.max(Some(fields(&rows[at]).1));
        }
    }
    best
}

/// The valid tree components of `path`, or `None` when it is not a path a
/// tree can name (a corrupted or legacy marker, which cannot be whiteouted).
fn components(path: &str) -> Option<Vec<PathName>> {
    if path.is_empty() {
        return None;
    }
    path.split('/')
        .filter(|name| !name.is_empty())
        .map(|name| PathName::new(name).ok())
        .collect()
}

/// The paths hidden at `node`: each marker whose governing frontier is at
/// least the node's serial and whose entry exists in `root`, with a path an
/// already selected ancestor governs left out. The full §10 elements carry
/// the governing frontier for the `Removed` refusal. A marker that names no
/// valid tree path is itself unmaterializable and refuses the build.
pub fn hidden_paths(
    store: &Arc<Store>,
    stack: LayerStackId,
    reader: &dyn AuthenticatedObjects,
    root: FilesystemRootId,
    node: NodeId,
) -> Result<Vec<RemovedPath>, RemovalError> {
    let found = removals(store.published(|history| history.node_path_removals(stack, node)))?;
    hidden_in(found, reader, root)
}

/// [`hidden_paths`] over an already read node position and markers.
fn hidden_in(
    found: NodeRemovals,
    reader: &dyn AuthenticatedObjects,
    root: FilesystemRootId,
) -> Result<Vec<RemovedPath>, RemovalError> {
    let Some((serial, markers)) = found else {
        return Ok(Vec::new());
    };
    if markers.is_empty() {
        return Ok(Vec::new());
    }
    let tree = TreeTable::open(reader, root)?;
    let mut paths = Vec::new();
    let mut invalid = Vec::new();
    let ordered = markers.len() > 8 && markers.windows(2).all(|w| w[0].path < w[1].path);
    for marker in &markers {
        if marker.path.is_empty() {
            continue;
        }
        let ancestor = governing(&markers, &marker.path, ordered, |m| {
            (&m.path, m.frontier_serial)
        });
        let frontier = marker.frontier_serial.max(ancestor.unwrap_or_default());
        if frontier < serial {
            continue;
        }
        let Ok(path) = std::str::from_utf8(&marker.path) else {
            invalid.push(RemovedPath::new(
                String::from_utf8_lossy(&marker.path),
                frontier,
            ));
            continue;
        };
        let Some(names) = components(path) else {
            invalid.push(RemovedPath::new(path, frontier));
            continue;
        };
        if entry_names(reader, &tree, &names)?.is_none() {
            continue;
        }
        paths.push(RemovedPath::new(path, frontier));
    }
    if !invalid.is_empty() {
        invalid.sort_by(|left, right| left.path.as_bytes().cmp(right.path.as_bytes()));
        invalid.dedup_by(|left, right| left.path == right.path);
        return Err(RemovalError::Unmaterializable(invalid));
    }
    if !ordered {
        paths.sort_by(|left, right| left.path.as_bytes().cmp(right.path.as_bytes()));
        paths.dedup_by(|a, b| a.path == b.path);
    }
    // Compact in place. Only the already selected prefix can govern a path.
    let mut kept = 0;
    for at in 0..paths.len() {
        let covered = governing(&paths[..kept], paths[at].path.as_bytes(), true, |row| {
            (row.path.as_bytes(), row.frontier_serial)
        });
        if covered.is_none() {
            paths.swap(kept, at);
            kept += 1;
        }
    }
    paths.truncate(kept);
    paths.shrink_to_fit();
    Ok(paths)
}

/// The entry at already checked components of one immutable tree.
fn entry_names(
    reader: &dyn AuthenticatedObjects,
    tree: &TreeTable,
    names: &[PathName],
) -> Result<Option<EntryFacts>, ContentError> {
    let mut serial = tree.root_serial();
    for name in names {
        match tree.lookup(reader, serial, name)? {
            Some(child) => serial = child,
            None => return Ok(None),
        }
    }
    Ok(tree
        .value(reader, serial)?
        .map(|value| EntryFacts { serial, value }))
}

/// One parent's final binding changes: the named entry is absent.
fn updates(
    reader: &dyn AuthenticatedObjects,
    tree: &TreeTable,
    paths: impl Iterator<Item = String>,
) -> Result<Vec<DirectoryUpdate>, ContentError> {
    let mut parents: BTreeMap<u64, Vec<(PathName, Option<u64>)>> = BTreeMap::new();
    for path in paths {
        let mut names = path.split('/').filter(|name| !name.is_empty()).peekable();
        let mut serial = tree.root_serial();
        while let Some(name) = names.next() {
            let name =
                PathName::new(name).map_err(|_| ContentError::InvalidRecord("removed path"))?;
            let Some(child) = tree.lookup(reader, serial, &name)? else {
                break;
            };
            if names.peek().is_none() {
                parents.entry(serial).or_default().push((name, None));
            } else {
                serial = child;
            }
        }
    }
    Ok(parents
        .into_iter()
        .map(|(parent, mut changes)| {
            changes.sort_by(|left, right| left.0.cmp(&right.0));
            changes.dedup_by(|left, right| left.0 == right.0);
            DirectoryUpdate { parent, changes }
        })
        .collect())
}

/// One immutable root with `paths` removed, or `root` when there is none.
///
/// A hidden folder releases every entry below it, so the update keeps its
/// state in the operation's records (`Store::merge_records`): in memory up to
/// their resident bound, then in this process's private spill file. They open
/// nothing of the Store, so this also runs inside the publication lane
/// (`merge_in_lane`), whose holder has already started a SQLite writer.
fn derived(
    store: &Store,
    reader: &dyn AuthenticatedObjects,
    save: &Save<'_>,
    root: FilesystemRootId,
    paths: impl ExactSizeIterator<Item = String>,
) -> Result<FilesystemRootId, RemovalError> {
    if paths.len() == 0 {
        return Ok(root);
    }
    let tree = TreeTable::open(reader, root)?;
    let directories = updates(reader, &tree, paths)?;
    if directories.is_empty() {
        return Ok(root);
    }
    let input = FilesystemInput {
        base: Some(root),
        scope: tree.root.scope(),
        root_serial: tree.root_serial(),
        directories: &directories,
        inodes: &[],
        new_inodes: &[],
        resources: FilesystemResources::default(),
    };
    let mut sink = save.sink();
    let mut objects = FilesystemObjects::new(reader, &mut sink);
    let (updated, failure) = store
        .merge_records(|records| update_filesystem_backed(&mut objects, &input, records))
        .map_err(RemovalError::Records)?;
    match (updated, failure) {
        (Ok(updated), _) => Ok(updated.root),
        (Err(_), Some(failure)) => Err(RemovalError::Records(failure)),
        (Err(error), None) => Err(RemovalError::Content(error)),
    }
}

/// The root of `node` with every entry the markers hide there removed.
///
/// A node above the frontier hides nothing, so this is the side's own root
/// and the three-way merge proceeds unchanged. A hidden side becomes absent;
/// a post-frontier re-creation on the other side is then an addition that
/// wins, deterministically, in either merge order.
pub fn derive_root(
    store: &Arc<Store>,
    stack: LayerStackId,
    reader: &dyn AuthenticatedObjects,
    save: &Save<'_>,
    node: NodeId,
    root: FilesystemRootId,
) -> Result<FilesystemRootId, RemovalError> {
    hidden_paths(store, stack, reader, root, node)
        .and_then(|paths| derived(store, reader, save, root, paths.into_iter().map(|p| p.path)))
        .map_err(|error| error.with_save(save))
}

/// [`derive_root`] for a merge or a publication, before its head moves. A
/// failed read through `ports` is refused with its own cause.
pub(super) fn derive_side(
    store: &Arc<Store>,
    stack: LayerStackId,
    ports: &StorePorts,
    save: &Save<'_>,
    node: NodeId,
    root: FilesystemRootId,
) -> Result<FilesystemRootId, SdkRefusal> {
    derive_root(store, stack, ports, save, node, root).map_err(|error| {
        match (error, ports.failure()) {
            (RemovalError::Ports(cause), _) | (RemovalError::Content(_), Ok(Some(cause))) => {
                crate::lookup::port_failure(&cause)
            }
            (error, _) => refusal(error),
        }
    })
}

/// A Commit's candidate root with every entry it inherited unchanged from
/// the bound base removed. A path whose inode serial or value differs from
/// the base was re-created after the binding, so it stays visible. `found`
/// is the bound node's position and markers
/// ([`BoundWorkspace::commit_removals`]).
pub(crate) fn materialize_commit(
    store: &Store,
    save: &Save<'_>,
    base: FilesystemRootId,
    found: NodeRemovals,
    candidate: FilesystemRootId,
) -> Result<FilesystemRootId, RemovalError> {
    // The candidate's objects are this Save's, not yet published: the Save
    // serves them, falling back to the Store for inherited ones.
    hidden_in(found, save, base)
        .and_then(|paths| {
            if paths.is_empty() {
                return Ok(candidate);
            }
            let base_tree = TreeTable::open(save, base)?;
            let next = TreeTable::open(save, candidate)?;
            let mut remove = Vec::new();
            for path in paths {
                inherited(save, &base_tree, &next, path.path, &mut remove)?;
            }
            derived(store, save, save, candidate, remove.into_iter())
        })
        .map_err(|error| error.with_save(save))
}

/// The names left to compare in one folder, each with the serial it binds.
type Names = std::vec::IntoIter<(PathName, u64)>;

/// Collects the entries of `path` that `next` inherited unchanged from
/// `base`: the whole entry when serial and value are equal, else the equal
/// children below two directories. A changed file or a new inode is a
/// re-creation and stays.
///
/// Both trees are walked down together once, in a loop: a call per folder had
/// no stack for a deep tree, and looking each entry up from the root took time
/// with the square of its depth (#1691). Each open folder keeps the names left
/// in it; what they bind is read when their turn comes.
fn inherited(
    reader: &dyn AuthenticatedObjects,
    base: &TreeTable,
    next: &TreeTable,
    path: String,
    remove: &mut Vec<String>,
) -> Result<(), ContentError> {
    // Validate the entire path before either lookup. Only names are shared:
    // each snapshot resolves its own serials, base first even on a miss.
    let Some(names) = components(&path) else {
        return Ok(());
    };
    let entries = entry_names(reader, base, &names)?.zip(entry_names(reader, next, &names)?);
    drop(names);
    let mut open: Vec<(String, u64, Names)> = Vec::new();
    let mut at = entries.map(|(base, next)| (path, base, next));
    loop {
        if let Some((path, before, after)) = at.take() {
            if before.serial == after.serial && same_value(&before.value, &after.value) {
                remove.push(path);
            } else if before.value.kind == InodeKind::Directory
                && after.value.kind == InodeKind::Directory
            {
                let mut names = Vec::new();
                list_directory(reader, before.value.content_root, |name, serial| {
                    names.push((name.clone(), serial));
                    Ok(true)
                })?;
                open.push((path, after.serial, names.into_iter()));
            }
        }
        let Some((folder, there, names)) = open.last_mut() else {
            return Ok(());
        };
        let Some((name, serial)) = names.next() else {
            open.pop();
            continue;
        };
        let Some(there) = next.lookup(reader, *there, &name)? else {
            continue;
        };
        let values = (base.value(reader, serial)?).zip(next.value(reader, there)?);
        at = values.map(|(before, after)| {
            (
                join(folder, &name),
                EntryFacts {
                    serial,
                    value: before,
                },
                EntryFacts {
                    serial: there,
                    value: after,
                },
            )
        });
    }
}

impl BoundWorkspace {
    /// Writes one whiteout into this Workspace's overlay for every path the
    /// markers hide at its bound node, so a mounted view hides it and the
    /// next Commit records a real deletion. A path already re-created in the
    /// overlay is absent from the base view lookup and is left alone. The
    /// bound node's serial and the markers are one statement, and the tree
    /// lookups are demands, each borrowing a pooled reader (#394).
    ///
    /// With a registered mount admission the answer is kept for this
    /// Workspace's Commits ([`KnownRemovals`]).
    pub fn materialize_removals(&self) -> Result<(), SdkRefusal> {
        self.materialize_removals_with(None)
    }
    /// [`Self::materialize_removals`] with the bound node's removals when
    /// the mount's registration read them after the intent committed
    /// (`HistoryCatalog::gc_register_mount`, #768 step B); `None` reads them
    /// here on a pooled reader borrowed for the lookup.
    pub(crate) fn materialize_removals_with(
        &self,
        known: Option<NodeRemovals>,
    ) -> Result<(), SdkRefusal> {
        let snapshot = self
            .snapshot()
            .map_err(crate::filesystem::change::mutation::failure)?;
        let (stack, node) = (snapshot.branch.stack, node_of(&snapshot));
        let found = match known {
            Some(found) => found,
            None => removals(self.published(|history| history.node_path_removals(stack, node)))
                .map_err(refusal)?,
        };
        self.keep_removals(node, &found);
        let reader = self.store.ports_for(snapshot.scope, self.identity());
        let paths = hidden_in(found, &*reader, FilesystemRootId(snapshot.effective_root))
            .map_err(refusal)?;
        if paths.is_empty() {
            return Ok(());
        }
        let mut mutation = Mutation::new(self)?;
        for path in paths {
            let absolute = format!("/{}", path.path);
            if mutation.optional(&absolute)?.is_some() {
                mutation.remove(&absolute, true)?;
            }
        }
        mutation.finish()
    }
    /// The position and markers a Commit's whiteout step needs for `node`:
    /// kept ones when this Workspace knows them for that node under its
    /// mount admission ([`KnownRemovals`]); otherwise, and for a catalog
    /// with no admission, read as before, on the control reader.
    pub(crate) fn commit_removals(
        &self,
        stack: LayerStackId,
        node: NodeId,
    ) -> Result<NodeRemovals, RemovalError> {
        if let Some(found) = self.kept_removals(node) {
            return Ok(found);
        }
        removals(
            self.store
                .published(|history| history.node_path_removals(stack, node)),
        )
    }
    /// `node`'s kept markers with its `history_serial`, for a file call's
    /// hidden-path check (#818 W1): kept only under a registered mount
    /// admission, for that exact node and within [`KEPT_REMOVAL_BYTES`]. A
    /// node kept as absent, or one this Workspace published, hides nothing:
    /// serial 0 and no markers. `None` when nothing is kept (no admission,
    /// another node, an over-bound set, a poisoned slot): the caller reads.
    pub(crate) fn kept_markers(&self, node: NodeId) -> Option<(u64, Vec<PathRemovalRecord>)> {
        self.kept_removals(node).map(Option::unwrap_or_default)
    }
    /// The [`KnownRemovals`] answer this Workspace keeps for `node`, if any.
    fn kept_removals(&self, node: NodeId) -> Option<NodeRemovals> {
        self.gc_op?;
        let kept = self.removals.lock().ok()?;
        kept.as_ref()
            .filter(|known| known.node == node)
            .map(|known| known.found.clone())
    }
    /// Records that this Workspace published `node`, a Commit: it hides
    /// nothing ([`KnownRemovals`]).
    pub(crate) fn published_removals(&self, node: NodeId) {
        self.keep_removals(node, &None);
    }
    /// Keeps `found` for `node` only under a registered mount admission and
    /// within [`KEPT_REMOVAL_BYTES`]; otherwise, or in a poisoned slot,
    /// nothing is kept, and the next Commit reads.
    fn keep_removals(&self, node: NodeId, found: &NodeRemovals) {
        if self.gc_op.is_none() {
            return;
        }
        if let Ok(mut kept) = self.removals.lock() {
            *kept = (charge(found) <= KEPT_REMOVAL_BYTES).then(|| KnownRemovals {
                node,
                found: found.clone(),
            });
        }
    }
}
