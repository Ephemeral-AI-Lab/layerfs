//! Child-directory counts of immutable base directories.
//!
//! The canonical format stores no such count: a directory row is a name and a
//! serial, and an inode's reference count is not a POSIX link count. The
//! number of a base directory's bindings that are directories is therefore
//! derived, by listing it in bounded windows and reading the kinds of the
//! listed serials. A serial's kind never changes, so the answer is a pure
//! function of the directory's content root and is remembered under it.
use crate::BaseView;
use layerfs_content::filesystem::tree::directory::root_shapes;
use layerfs_content::filesystem::tree::directory::{
    list_after, read_checked_pages, DirectoryReadWork,
};
use layerfs_content::filesystem::tree::inode::{lookup_many, InodeReadWork};
use layerfs_content::filesystem::{DirectoryRoot, FilesystemRead, FilesystemRootId, PathName};
use layerfs_content::object::inode_leaf::{InodeKind, InodeValue};
use layerfs_content::AuthenticatedObjects;
use layerfs_content::{ContentError, ContentResult, ObjectId};
use std::collections::BTreeMap;

/// Remembered counts. A fixed number of entries for the whole daemon, shared
/// by every Workspace through the canonical cache owner: it does not grow
/// with directories, files or mutations. One entry is 88 logical bytes: the
/// 32-byte content root, the count and its age in one map, the age and the
/// content root in the other; 1,441,792 bytes at capacity. This is
/// accounting of the stored values, not a measured allocation.
pub const DIRECTORY_COUNT_CAPACITY: usize = 16_384;
/// Changed directories one Commit remembers counts for, one inode demand.
pub(crate) const REMEMBERED_DIRECTORIES: usize = 256;
/// Bindings listed, and kinds resolved, per window of one derivation.
const WINDOW_ENTRIES: usize = 256;
/// Encoded row bytes per listing window. One row is at most 265 bytes.
const WINDOW_BYTES: usize = 64 * 1024;
/// Maximum child serials resolved in one `lookup_many` wave of
/// [`BaseView::subdirs_batch`].
const SERIAL_BATCH_LIMIT: usize = 131_072;

const NOT_REMEMBERED: ContentError = ContentError::ProviderFailure {
    what: "base directory count not resident",
};

/// Least-recently-used counts by content root. Eviction loses a remembered
/// answer and nothing else: the next demand derives it again.
#[derive(Default)]
pub(crate) struct DirectoryCounts {
    counts: BTreeMap<ObjectId, (u64, u64)>,
    ages: BTreeMap<(u64, ObjectId), ()>,
    epoch: u64,
}
impl DirectoryCounts {
    pub(crate) fn get(&mut self, root: ObjectId) -> Option<u64> {
        let (count, age) = self.counts.get_mut(&root)?;
        // A saturated epoch only stops reordering; keys stay unique.
        self.epoch = self.epoch.saturating_add(1);
        self.ages.remove(&(*age, root));
        *age = self.epoch;
        self.ages.insert((*age, root), ());
        Some(*count)
    }
    pub(crate) fn insert(&mut self, root: ObjectId, count: u64) {
        if let Some((_, age)) = self.counts.remove(&root) {
            self.ages.remove(&(age, root));
        }
        while self.counts.len() >= DIRECTORY_COUNT_CAPACITY {
            let Some(((_, oldest), ())) = self.ages.pop_first() else {
                break;
            };
            self.counts.remove(&oldest);
        }
        self.epoch = self.epoch.saturating_add(1);
        self.counts.insert(root, (count, self.epoch));
        self.ages.insert((self.epoch, root), ());
    }
    pub(crate) fn len(&self) -> usize {
        self.counts.len()
    }
}
impl BaseView {
    /// The number of this base directory's bindings that are directories.
    /// Reads the directory root page for its entry count; see
    /// [`BaseView::subdirs_among`].
    pub fn subdirs(&self, value: InodeValue) -> ContentResult<u64> {
        self.subdirs_among(value, self.entries(value)?)
    }
    /// The child-directory count of a base directory with `entries` bindings.
    ///
    /// An empty directory answers without a read, a remembered root without a
    /// listing. Otherwise the directory is listed in windows of at most
    /// [`WINDOW_ENTRIES`] rows and [`WINDOW_BYTES`] bytes, each resolved with
    /// one batch inode demand, so nothing held grows with the directory. That
    /// derivation is provider work: a memory-only client never performs it
    /// and reports the count as not resident instead, which leaves an owner
    /// visit undecided exactly like any other base fact it does not hold.
    pub(crate) fn subdirs_among(&self, value: InodeValue, entries: u64) -> ContentResult<u64> {
        if value.kind != InodeKind::Directory {
            return Err(ContentError::WrongLogicalRole);
        }
        if entries == 0 {
            return Ok(0);
        }
        let client = self.client();
        if let Some(count) = client.directory_count(value.content_root)? {
            return Ok(count);
        }
        if client.is_resident() {
            return Err(NOT_REMEMBERED);
        }
        let mut work = DirectoryReadWork::default();
        let mut after: Option<PathName> = None;
        let (mut listed, mut count) = (0_u64, 0_u64);
        loop {
            let page = list_after(
                client.as_ref(),
                DirectoryRoot(value.content_root),
                after.as_ref(),
                WINDOW_ENTRIES,
                WINDOW_BYTES,
                &mut work,
            )?;
            let serials: Vec<u64> = page.entries.iter().map(|(_, serial)| *serial).collect();
            let kinds = &mut InodeReadWork::default();
            for bound in lookup_many(client.as_ref(), self.table(), &serials, kinds)? {
                let bound = bound.ok_or(ContentError::InvalidRecord("bound inode is absent"))?;
                count += u64::from(bound.kind == InodeKind::Directory);
            }
            listed += serials.len() as u64;
            match page.continuation {
                Some(name) => after = Some(name),
                None => break,
            }
        }
        if listed != entries {
            return Err(ContentError::InvalidRecord("directory entry count"));
        }
        client.remember_directory_count(value.content_root, count)?;
        Ok(count)
    }

    /// Child-directory counts of `directories`, keyed by `content_root`.
    ///
    /// Reads uncached directory root pages in one grouped demand, descends
    /// multi-level subdirectories level by level across the group, and resolves
    /// child inode kinds in bounded `lookup_many` waves. Any oversized
    /// directory above `SERIAL_BATCH_LIMIT` falls back to streaming
    /// [`BaseView::subdirs_among`].
    pub(crate) fn subdirs_batch(
        &self,
        directories: &[InodeValue],
    ) -> ContentResult<BTreeMap<ObjectId, u64>> {
        let mut counts = BTreeMap::new();
        if directories.is_empty() {
            return Ok(counts);
        }
        let mut unique = BTreeMap::new();
        for &value in directories {
            if value.kind != InodeKind::Directory {
                return Err(ContentError::WrongLogicalRole);
            }
            unique.entry(value.content_root).or_insert(value);
        }
        let client = self.client();
        let roots: Vec<ObjectId> = unique.keys().copied().collect();
        let cached = client.directory_counts(&roots)?;
        let mut uncached = Vec::new();
        for (root, count) in roots.into_iter().zip(cached) {
            match count {
                Some(count) => {
                    counts.insert(root, count);
                }
                None => uncached.push((root, unique[&root])),
            }
        }
        if uncached.is_empty() {
            return Ok(counts);
        }
        if client.is_resident() {
            return Err(NOT_REMEMBERED);
        }

        struct PendingDir {
            root: ObjectId,
            expected: u64,
            serials: Vec<u64>,
        }
        let root_demands: Vec<_> = uncached
            .iter()
            .map(|&(root, _)| (root, true, None))
            .collect();
        let root_pages = read_checked_pages(client.as_ref(), &root_demands)?;
        let mut ready: Vec<(ObjectId, Vec<u64>)> = Vec::new();
        let mut multi: Vec<PendingDir> = Vec::new();
        let mut frontier: Vec<(usize, ObjectId, u8, PathName)> = Vec::new();
        let mut large: Vec<(InodeValue, u64)> = Vec::new();
        for ((root, value), page) in uncached.into_iter().zip(root_pages) {
            if page.count == 0 {
                counts.insert(root, 0);
            } else if page.level == 0 {
                if page.serials.len() as u64 != page.count {
                    return Err(ContentError::InvalidRecord("directory entry count"));
                }
                ready.push((root, page.serials));
            } else if page.count <= SERIAL_BATCH_LIMIT as u64 {
                let dir_idx = multi.len();
                multi.push(PendingDir {
                    root,
                    expected: page.count,
                    serials: Vec::with_capacity(page.count as usize),
                });
                for (child, level, max) in page.children {
                    frontier.push((dir_idx, child, level, max));
                }
            } else {
                large.push((value, page.count));
            }
        }

        while !frontier.is_empty() {
            let demands: Vec<_> = frontier
                .iter()
                .map(|(_, id, level, max)| (*id, false, Some((*level, max.clone()))))
                .collect();
            let pages = read_checked_pages(client.as_ref(), &demands)?;
            let mut next = Vec::new();
            for ((dir_idx, ..), page) in frontier.into_iter().zip(pages) {
                if page.level == 0 {
                    multi[dir_idx].serials.extend_from_slice(&page.serials);
                } else {
                    for (child, level, max) in page.children {
                        next.push((dir_idx, child, level, max));
                    }
                }
            }
            frontier = next;
        }
        for dir in multi {
            if dir.serials.len() as u64 != dir.expected {
                return Err(ContentError::InvalidRecord("directory entry count"));
            }
            ready.push((dir.root, dir.serials));
        }

        let table = self.table();
        let mut work = InodeReadWork::default();
        let mut index = 0;
        while index < ready.len() {
            let mut wave_serials = Vec::new();
            let mut spans = Vec::new();
            while index < ready.len() {
                let len = ready[index].1.len();
                if !spans.is_empty() && wave_serials.len() + len > SERIAL_BATCH_LIMIT {
                    break;
                }
                let start = wave_serials.len();
                wave_serials.extend_from_slice(&ready[index].1);
                spans.push((ready[index].0, start, len));
                index += 1;
            }
            let values = lookup_many(client.as_ref(), table, &wave_serials, &mut work)?;
            let mut remembered = Vec::with_capacity(spans.len());
            for (root, start, len) in spans {
                let mut count = 0_u64;
                for bound in &values[start..start + len] {
                    let bound =
                        bound.ok_or(ContentError::InvalidRecord("bound inode is absent"))?;
                    count += u64::from(bound.kind == InodeKind::Directory);
                }
                remembered.push((root, count));
                counts.insert(root, count);
            }
            client.remember_directory_counts(&remembered)?;
        }

        for (value, entries) in large {
            let count = self.subdirs_among(value, entries)?;
            counts.insert(value.content_root, count);
        }
        Ok(counts)
    }

    /// Remembers each changed directory's count under its content root in
    /// the just-built `root` (#367). A Commit gives every changed directory
    /// a new root, and without this the next change there lists the whole
    /// directory again in `subdirs_among`. `rows` are the Workspace's
    /// (serial, entries, subdirs): exact counts of what was constructed. A
    /// row whose new root page holds another entry count is not remembered.
    pub(crate) fn remember_constructed_counts(
        &self,
        objects: &dyn AuthenticatedObjects,
        root: FilesystemRootId,
        rows: &[(u64, u64, u64)],
    ) -> ContentResult<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let serials: Vec<u64> = rows.iter().map(|(serial, ..)| *serial).collect();
        let values = FilesystemRead::new(objects, root)?.lookup_inodes(&serials)?;
        let mut kept = Vec::with_capacity(rows.len());
        for (&(_, entries, subdirs), value) in rows.iter().zip(values) {
            let Some(value) = value.filter(|v| v.kind == InodeKind::Directory) else {
                continue;
            };
            if subdirs <= entries {
                kept.push((DirectoryRoot(value.content_root), entries, subdirs));
            }
        }
        // Every kept root page in one grouped demand (#810 F3): at most
        // REMEMBERED_DIRECTORIES pages, not one read per directory.
        let roots: Vec<DirectoryRoot> = kept.iter().map(|(root, ..)| *root).collect();
        let shapes = root_shapes(objects, &roots)?;
        let client = self.client();
        for ((root, entries, subdirs), (_, count)) in kept.into_iter().zip(shapes) {
            if count == entries {
                client.remember_constructed_count(root.0, subdirs)?;
            }
        }
        Ok(())
    }
}
