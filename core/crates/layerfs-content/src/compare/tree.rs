//! Root-against-root comparison at inode, binding and path level.
//!
//! Changed inodes come from the page-skipping difference of the two inode
//! tables, and changed names from the directories among them, so detecting a
//! change costs work proportional to the change, not to the namespace. Paths
//! are not stored in the canonical tree: a breadth-first walk from the root
//! names the changed inodes and stops once every one is found. Each walk and
//! every listing is bounded by an explicit entry limit; reaching it is
//! reported as truncation, never as a smaller complete answer.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::pages::{difference, DifferenceWork};
use crate::error::{ContentError, ContentResult};
use crate::filesystem::name::path::PathName;
use crate::filesystem::root::FilesystemRootId;
use crate::filesystem::tree::pages::format::{CompactDirectory, CompactInodes};
use crate::object::inode_leaf::{InodeKind, InodeMetadata, InodeValue};
use crate::object::{AuthenticatedObjects, ObjectId};

use crate::filesystem::tree::entries::{join, locate, subtree, EntryFacts, TreeTable};

/// Values equal apart from the derived reference count.
pub fn same_value(left: &InodeValue, right: &InodeValue) -> bool {
    left.kind == right.kind
        && left.content_root == right.content_root
        && left.metadata_root == right.metadata_root
}

/// Semantic equality of two values, including opaque metadata attributes.
pub fn same_inode(
    reader: &dyn AuthenticatedObjects,
    left: &InodeValue,
    right: &InodeValue,
    work: &mut crate::filesystem::tree::attribute::AttributeReadWork,
) -> ContentResult<bool> {
    if same_value(left, right) {
        return Ok(true);
    }
    if left.kind != right.kind || left.content_root != right.content_root {
        return Ok(false);
    }
    same_metadata(
        reader,
        left.kind,
        left.metadata_root,
        right.metadata_root,
        work,
    )
}

/// Whether two metadata fields have the same portable and opaque attributes.
/// Rooted forms use canonical tree identity. A mixed pair can be equal only
/// when the tree contains exactly the two keys represented inline.
pub fn same_metadata(
    reader: &dyn AuthenticatedObjects,
    kind: InodeKind,
    left: InodeMetadata,
    right: InodeMetadata,
    work: &mut crate::filesystem::tree::attribute::AttributeReadWork,
) -> ContentResult<bool> {
    if left == right {
        return Ok(true);
    }
    let (root, inline) = match (left, right) {
        (InodeMetadata::Root(root), InodeMetadata::Inline(inline))
        | (InodeMetadata::Inline(inline), InodeMetadata::Root(root)) => (root, inline),
        _ => return Ok(false),
    };
    crate::filesystem::tree::attribute::read::matches_inline(reader, root, kind, inline, work)
}

/// Every inode whose value differs between two roots, in serial order.
pub fn inode_changes(
    reader: &dyn AuthenticatedObjects,
    left: &TreeTable,
    right: &TreeTable,
    work: &mut DifferenceWork,
    mut visit: impl FnMut(u64, Option<&InodeValue>, Option<&InodeValue>) -> ContentResult<()>,
) -> ContentResult<()> {
    let mut metadata = crate::filesystem::tree::attribute::AttributeReadWork::default();
    difference::<CompactInodes>(
        reader,
        Some(left.table.root),
        Some(right.table.root),
        work,
        |serial, before, after| match (before, after) {
            (Some(a), Some(b)) if same_inode(reader, a, b, &mut metadata)? => Ok(()),
            _ => visit(*serial, before, after),
        },
    )
}

/// Every inode whose stored value differs between two roots, reference counts
/// included, in serial order. An absent left side is an empty table.
pub fn inode_differences(
    reader: &dyn AuthenticatedObjects,
    left: Option<&TreeTable>,
    right: &TreeTable,
    work: &mut DifferenceWork,
    mut visit: impl FnMut(u64, Option<&InodeValue>, Option<&InodeValue>) -> ContentResult<()>,
) -> ContentResult<()> {
    difference::<CompactInodes>(
        reader,
        left.map(|tree| tree.table.root),
        Some(right.table.root),
        work,
        |serial, before, after| visit(*serial, before, after),
    )
}

/// Most changed directories retained for reuse after logical counting.
/// Larger changes stream bindings from their immutable roots.
const RETAINED_DIRECTORIES: usize = 4096;
/// A directory whose listing changed: its serial, the listing it had (`None`:
/// it was not there) and the one it has.
pub type ChangedDirectory = (u64, Option<ObjectId>, ObjectId);

/// Bounded reuse of the directory changes found during logical counting.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ChangedDirectories {
    entries: Vec<ChangedDirectory>,
    roots: Option<(FilesystemRootId, FilesystemRootId)>,
    count: usize,
}

impl ChangedDirectories {
    pub(crate) fn between(before: FilesystemRootId, after: FilesystemRootId) -> Self {
        let mut changes = Self::default();
        changes.bind_roots(before, after);
        changes
    }

    pub(crate) fn bind_roots(&mut self, before: FilesystemRootId, after: FilesystemRootId) {
        self.roots = Some((before, after));
    }

    /// Notes one changed inode row: kept when it is a directory on the right
    /// whose listing differs from the left's.
    pub(crate) fn note(
        &mut self,
        serial: u64,
        before: Option<&InodeValue>,
        after: Option<&InodeValue>,
    ) {
        let listing = |value: Option<&InodeValue>| {
            value
                .filter(|value| value.kind == InodeKind::Directory)
                .map(|value| value.content_root)
        };
        if let Some(now) = listing(after) {
            let was = listing(before);
            if was != Some(now) {
                self.count = self.count.saturating_add(1);
                if self.count <= RETAINED_DIRECTORIES {
                    self.entries.push((serial, was, now));
                } else if !self.entries.is_empty() {
                    self.entries = Vec::new();
                }
            }
        }
    }

    /// Directories noted.
    pub fn len(&self) -> usize {
        self.count
    }

    /// Whether none was noted.
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }
}

/// Every name binding `right` holds that `left` does not, as `(child, parent,
/// name)`: the new bindings of each directory whose listing changed, and every
/// binding of a directory `left` lacks. Work follows the change; with no
/// `left`, it is every binding of `right`.
pub fn new_bindings(
    reader: &dyn AuthenticatedObjects,
    left: Option<&TreeTable>,
    right: &TreeTable,
    visit: impl FnMut(u64, u64, &PathName) -> ContentResult<()>,
) -> ContentResult<()> {
    stream_bindings(reader, left, right, None, visit)
}

/// Directories one [`listing_changes`] window reads together: both root pages
/// of each fit one read-ahead demand.
pub const DIRECTORY_WINDOW: usize = 128;
const _: () = assert!(
    DIRECTORY_WINDOW * 2 * crate::filesystem::limits::MAXIMUM_PAGE_BYTES <= 2 * 1024 * 1024
);

/// The new bindings of every noted directory, as [`new_bindings`] visits
/// them, in the same order, read as [`listing_changes`] reads them. A
/// directory the left lacks is compared with the empty listing: all of its
/// bindings.
pub fn directory_bindings(
    reader: &dyn AuthenticatedObjects,
    directories: &ChangedDirectories,
    visit: impl FnMut(u64, u64, &PathName) -> ContentResult<()>,
) -> ContentResult<()> {
    directory_bindings_from(reader, directories, None, visit)
}

/// Visits new bindings from an inclusive parent and name. Earlier directories
/// are skipped without reading their pages; the boundary directory is compared
/// from its root and emits only names at or after the supplied name.
pub fn directory_bindings_from(
    reader: &dyn AuthenticatedObjects,
    directories: &ChangedDirectories,
    start: Option<(u64, &PathName)>,
    mut visit: impl FnMut(u64, u64, &PathName) -> ContentResult<()>,
) -> ContentResult<()> {
    if directories.len() > RETAINED_DIRECTORIES {
        let (before, after) = directories
            .roots
            .ok_or(ContentError::InvalidRecord("changed directory roots"))?;
        let left = TreeTable::open(reader, before)?;
        let right = TreeTable::open(reader, after)?;
        return stream_bindings(reader, Some(&left), &right, start, visit);
    }
    visit_directories(reader, &directories.entries, start, &mut visit)
}

/// Streams the inode difference and drains one bounded directory window at a time.
fn stream_bindings(
    reader: &dyn AuthenticatedObjects,
    left: Option<&TreeTable>,
    right: &TreeTable,
    start: Option<(u64, &PathName)>,
    mut visit: impl FnMut(u64, u64, &PathName) -> ContentResult<()>,
) -> ContentResult<()> {
    let mut window = ChangedDirectories::default();
    inode_differences(
        reader,
        left,
        right,
        &mut DifferenceWork::default(),
        |serial, before, after| {
            if start.is_some_and(|(parent, _)| serial < parent) {
                return Ok(());
            }
            window.note(serial, before, after);
            if window.len() == DIRECTORY_WINDOW {
                visit_directories(reader, &window.entries, start, &mut visit)?;
                window.entries.clear();
                window.count = 0;
            }
            Ok(())
        },
    )?;
    visit_directories(reader, &window.entries, start, &mut visit)
}

fn visit_directories(
    reader: &dyn AuthenticatedObjects,
    directories: &[ChangedDirectory],
    start: Option<(u64, &PathName)>,
    visit: &mut impl FnMut(u64, u64, &PathName) -> ContentResult<()>,
) -> ContentResult<()> {
    let first = start.map_or(0, |(parent, _)| {
        directories.partition_point(|entry| entry.0 < parent)
    });
    listing_changes(reader, &directories[first..], |parent, name, _, child| {
        let early = start.is_some_and(|(from, first)| parent == from && name < first);
        match child {
            Some(child) if !early => visit(child, parent, name),
            _ => Ok(()),
        }
    })
}

/// Every name whose binding differs between the two listings of each
/// directory, as `(parent, name, before, after)`, directory by directory as
/// they are given. They are taken a window at a time: the root pages of a
/// window's listings are read in one demand (#810 F1), and each directory's
/// difference then reads only its deeper changed pages, with its own
/// read-ahead.
pub fn listing_changes(
    reader: &dyn AuthenticatedObjects,
    directories: &[ChangedDirectory],
    mut visit: impl FnMut(u64, &PathName, Option<u64>, Option<u64>) -> ContentResult<()>,
) -> ContentResult<()> {
    let mut work = DifferenceWork::default();
    for window in directories.chunks(DIRECTORY_WINDOW) {
        let mut ids = Vec::with_capacity(window.len() * 2);
        for (_, was, now) in window {
            for id in was.iter().chain(std::iter::once(now)) {
                if !ids.contains(id) {
                    ids.push(*id);
                }
            }
        }
        let held = Held::read(reader, &ids)?;
        for (parent, was, now) in window {
            binding_changes(&held, *was, Some(*now), &mut work, |name, before, after| {
                visit(*parent, name, before, after)
            })?;
        }
    }
    Ok(())
}

/// One window's root pages, read in one demand and kept for the window; any
/// other page is read from `inner`, one demand per request as asked.
pub(crate) struct Held<'a> {
    inner: &'a dyn AuthenticatedObjects,
    pages: HashMap<ObjectId, Vec<u8>>,
}

impl<'a> Held<'a> {
    pub(crate) fn read(
        inner: &'a dyn AuthenticatedObjects,
        ids: &[ObjectId],
    ) -> ContentResult<Self> {
        let bodies = inner.read_canonical_batch(ids)?;
        if bodies.len() != ids.len() {
            return Err(ContentError::BatchCardinality {
                requested: ids.len(),
                returned: bodies.len(),
            });
        }
        Ok(Self {
            inner,
            pages: ids.iter().copied().zip(bodies).collect(),
        })
    }

    /// The body of a page this window read.
    pub(crate) fn page(&self, id: &ObjectId) -> Option<&[u8]> {
        self.pages.get(id).map(Vec::as_slice)
    }
}

impl AuthenticatedObjects for Held<'_> {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        let missing: Vec<ObjectId> = ids
            .iter()
            .filter(|id| !self.pages.contains_key(id))
            .copied()
            .collect();
        let mut read = if missing.is_empty() {
            Vec::new()
        } else {
            self.inner.read_canonical_batch(&missing)?
        };
        if read.len() != missing.len() {
            return Err(ContentError::BatchCardinality {
                requested: missing.len(),
                returned: read.len(),
            });
        }
        let mut read = read.drain(..);
        ids.iter()
            .map(|id| match self.pages.get(id) {
                Some(body) => Ok(body.clone()),
                None => read.next().ok_or(ContentError::BatchCardinality {
                    requested: ids.len(),
                    returned: 0,
                }),
            })
            .collect()
    }
}

/// Every name whose binding differs between two directory contents.
pub fn binding_changes(
    reader: &dyn AuthenticatedObjects,
    left: Option<ObjectId>,
    right: Option<ObjectId>,
    work: &mut DifferenceWork,
    mut visit: impl FnMut(&PathName, Option<u64>, Option<u64>) -> ContentResult<()>,
) -> ContentResult<()> {
    difference::<CompactDirectory>(reader, left, right, work, |name, before, after| {
        visit(name, before.copied(), after.copied())
    })
}

/// Kind of one path-level change from the left root to the right root.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChangeKind {
    /// Present only on the right.
    Added,
    /// Present only on the left.
    Removed,
    /// Present on both with a different inode or value.
    Modified,
}

/// One path-level change.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PathChange {
    /// Absolute path.
    pub path: String,
    /// Kind of change.
    pub kind: ChangeKind,
    /// The left entry, when present.
    pub left: Option<EntryFacts>,
    /// The right entry, when present.
    pub right: Option<EntryFacts>,
}

/// A bounded path-level comparison.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RootChanges {
    /// Changes in path order.
    pub entries: Vec<PathChange>,
    /// True when `limit` stopped the comparison early.
    pub truncated: bool,
    /// Sorted-tree work.
    pub work: DifferenceWork,
}

#[derive(Default)]
struct PathSides {
    left: Option<EntryFacts>,
    right: Option<EntryFacts>,
    directory_metadata: bool,
}

/// Path-level comparison of two roots, at most `limit` entries.
pub fn root_changes(
    reader: &dyn AuthenticatedObjects,
    left: FilesystemRootId,
    right: FilesystemRootId,
    limit: usize,
) -> ContentResult<RootChanges> {
    let mut out = RootChanges::default();
    if left == right {
        return Ok(out);
    }
    let (l, r) = (
        TreeTable::open(reader, left)?,
        TreeTable::open(reader, right)?,
    );
    let mut changed = BTreeMap::new();
    inode_changes(reader, &l, &r, &mut out.work, |serial, before, after| {
        changed.insert(serial, (before.copied(), after.copied()));
        Ok(())
    })?;
    let directory =
        |value: &Option<InodeValue>| value.filter(|value| value.kind == InodeKind::Directory);
    let mut wanted = BTreeSet::new();
    for (serial, (before, after)) in &changed {
        match (directory(before), directory(after), before, after) {
            (Some(_), Some(_), _, _) => {
                wanted.insert(*serial);
            }
            (None, None, Some(_), Some(_)) => {
                wanted.insert(*serial);
            }
            _ => {}
        }
    }
    let paths = locate(reader, &r, &wanted, limit)?;
    out.truncated |= paths.len() < wanted.len();
    let mut entries = BTreeMap::new();
    let mut metadata = crate::filesystem::tree::attribute::AttributeReadWork::default();
    for (serial, (before, after)) in &changed {
        if entries.len() >= limit {
            out.truncated = true;
            break;
        }
        let (Some(before), Some(after)) = (before, after) else {
            continue;
        };
        let Some(path) = paths.get(serial) else {
            continue;
        };
        if before.kind == InodeKind::Directory && after.kind == InodeKind::Directory {
            // When the content roots agree, inode_changes already compared
            // the metadata. Binding changes take precedence at a
            // path where the directory was moved or replaced.
            if before.metadata_root != after.metadata_root
                && !entries.contains_key(path)
                && (before.content_root == after.content_root
                    || !same_metadata(
                        reader,
                        InodeKind::Directory,
                        before.metadata_root,
                        after.metadata_root,
                        &mut metadata,
                    )?)
            {
                entries.insert(
                    path.clone(),
                    PathSides {
                        left: Some(EntryFacts {
                            serial: *serial,
                            value: *before,
                        }),
                        right: Some(EntryFacts {
                            serial: *serial,
                            value: *after,
                        }),
                        directory_metadata: true,
                    },
                );
            }
            let mut bindings = Vec::new();
            binding_changes(
                reader,
                Some(before.content_root),
                Some(after.content_root),
                &mut out.work,
                |name, was, now| {
                    bindings.push((join(path, name), was, now));
                    Ok(())
                },
            )?;
            for (child, was, now) in bindings {
                for (tree, serial, kind) in
                    [(&l, was, ChangeKind::Removed), (&r, now, ChangeKind::Added)]
                {
                    let Some(serial) = serial else { continue };
                    let value = tree
                        .value(reader, serial)?
                        .ok_or(ContentError::InvalidRecord("bound inode record"))?;
                    record(
                        &mut entries,
                        child.clone(),
                        kind,
                        EntryFacts { serial, value },
                    );
                    if value.kind == InodeKind::Directory {
                        let mut below = Vec::new();
                        let complete = subtree(reader, tree, &child, serial, limit, &mut below)?;
                        out.truncated |= !complete;
                        for (path, serial, value) in below {
                            record(&mut entries, path, kind, EntryFacts { serial, value });
                        }
                    }
                }
            }
        } else if before.kind != InodeKind::Directory && after.kind != InodeKind::Directory {
            let (serial, before, after) = (*serial, *before, *after);
            record(
                &mut entries,
                path.clone(),
                ChangeKind::Removed,
                EntryFacts {
                    serial,
                    value: before,
                },
            );
            record(
                &mut entries,
                path.clone(),
                ChangeKind::Added,
                EntryFacts {
                    serial,
                    value: after,
                },
            );
        }
    }
    let mut kept = Vec::new();
    for (path, entry) in entries {
        let kind = match (entry.left, entry.right) {
            (Some(a), Some(b)) => {
                if !entry.directory_metadata
                    && a.serial == b.serial
                    && same_inode(reader, &a.value, &b.value, &mut metadata)?
                {
                    continue;
                }
                ChangeKind::Modified
            }
            (Some(_), None) => ChangeKind::Removed,
            _ => ChangeKind::Added,
        };
        kept.push(PathChange {
            path,
            kind,
            left: entry.left,
            right: entry.right,
        });
    }
    out.entries = kept.into_iter().take(limit).collect();
    if out.entries.len() >= limit {
        out.truncated = true;
    }
    Ok(out)
}

/// Records one side of a path; both sides make the path Modified.
fn record(
    entries: &mut BTreeMap<String, PathSides>,
    path: String,
    kind: ChangeKind,
    facts: EntryFacts,
) {
    let entry = entries.entry(path).or_default();
    if entry.directory_metadata {
        *entry = PathSides::default();
    }
    match kind {
        ChangeKind::Removed => entry.left = Some(facts),
        _ => entry.right = Some(facts),
    }
}
