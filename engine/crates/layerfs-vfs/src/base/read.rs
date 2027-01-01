//! Demand reads through current public content APIs, without a base-tree mirror.
use crate::base::{
    inode_memo::Extent,
    streams::{Sibling, SIBLING_PREFETCH_MIN_CACHE},
    walk::SiblingScan,
};
use crate::{CanonicalClient, WorkspaceResult};
use layerfs_content::file::mapping::{FileState, ReadStream};
use layerfs_content::filesystem::tree::attribute::PortableMetadata;
use layerfs_content::filesystem::tree::directory::read::{
    leaves_of, list_after, list_after_bytes_ahead, lookup_counted, lookup_many as names_in,
    root_shape, root_shapes, DirectoryReadWork, ListingPage,
};
use layerfs_content::filesystem::tree::inode::{
    lookup, lookup_many, rows_after, visit_many, InodeReadWork, InodeTable,
};
use layerfs_content::filesystem::{
    DirectoryListing, DirectoryRoot, FilesystemRead, FilesystemRoot, FilesystemRootId, InodeScope,
    PathName, Resolved, SymlinkTarget,
};
use layerfs_content::object::inode_leaf::{InodeKind, InodeValue};
use layerfs_content::{
    AuthenticatedObjects, ContentError, ContentResult, FileView, ObjectId, SharedSlice,
};
use layerfs_telemetry::timer::Timing;
use std::{io::Write, ops::Range, sync::Arc};

/// Directory entries after a looked-up file whose lengths one demand
/// remembers with its own (#356 F-032), and the files a file's length is
/// asked with when it is not looked up.
pub(crate) const SIBLING_LENGTHS: usize = 128;
/// Encoded listing bytes of that window. One row is at most 265 bytes.
const SIBLING_BYTES: usize = 64 * 1024;
/// Sibling window sizes for a confirmed sequential scan of a multi-leaf
/// directory: exact multiples of `1 + SIBLING_LENGTHS` (129) minus `first`,
/// bounded at 1,032 files per demand.
const SEQUENTIAL_SIBLING_FIRST: usize = 4 * (SIBLING_LENGTHS + 1) - 1;
const SEQUENTIAL_SIBLING_MAX: usize = 8 * (SIBLING_LENGTHS + 1) - 1;
const SEQUENTIAL_SIBLING_BYTES: usize = 512 * 1024;
/// Cached entries checked after the previous window end to tolerate a few
/// intervening subdirectories or symlinks during a sequential scan.
const SEQUENTIAL_GAP_CHECK: usize = 8;
/// Minimum continuation window before `list_after_bytes` warms ahead leaves.
const LIST_AHEAD_MIN_ENTRIES: usize = 8;
const LIST_AHEAD_MIN_BYTES: usize = 4096;

/// A planned name's serial and value, if its directory binds it (#818 W6).
pub type Planned = Option<(u64, InodeValue)>;
/// Immutable binding whose identity remains valid across later local installs.
pub(crate) type ResidentSlice = (
    Option<InodeValue>,
    Option<u64>,
    ContentResult<Option<(SharedSlice, u64)>>,
);

#[derive(Clone)]
pub struct BaseView {
    client: Arc<CanonicalClient>,
    identity: FilesystemRootId,
    root: FilesystemRoot,
}
/// Exact portable metadata plus content-derived length of one immutable inode.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BaseStat {
    pub serial: u64,
    pub value: InodeValue,
    pub metadata: PortableMetadata,
    pub logical_len: u64,
}
/// Stable immutable file classification and source, retained before external IO.
pub struct BaseRead {
    client: Arc<CanonicalClient>,
    file: FileView,
    start: u64,
    end: u64,
}
impl BaseView {
    /// Checks root/profile/scope with one canonical root acquisition, no scan.
    pub fn open(
        client: Arc<CanonicalClient>,
        identity: FilesystemRootId,
        scope: InodeScope,
    ) -> ContentResult<Self> {
        let root = FilesystemRead::new(client.as_ref(), identity)?.root();
        if root.scope() != scope {
            return Err(ContentError::ScopeMismatch {
                what: "base root scope",
            });
        }
        Ok(Self {
            client,
            identity,
            root,
        })
    }
    pub const fn identity(&self) -> FilesystemRootId {
        self.identity
    }
    pub const fn root(&self) -> FilesystemRoot {
        self.root
    }
    /// Retains the already checked root metadata with an operation's provider.
    /// No acquisition, namespace traversal or materialization occurs here.
    /// The caller must authorize the provider for this binding's context.
    pub fn with_client(&self, client: Arc<CanonicalClient>) -> Self {
        Self {
            client,
            identity: self.identity,
            root: self.root,
        }
    }
    pub(crate) fn client(&self) -> Arc<CanonicalClient> {
        self.client.clone()
    }
    pub(crate) fn rebind(&self, identity: FilesystemRootId) -> ContentResult<Self> {
        Self::open(self.client.clone(), identity, self.root.scope())
    }
    /// This binding when `root` is its own, else this client bound to `root`:
    /// the base a retained read window names, whatever was installed since.
    pub(crate) fn at(&self, root: [u8; 32]) -> ContentResult<std::borrow::Cow<'_, Self>> {
        if root == self.identity.0.to_bytes() {
            return Ok(std::borrow::Cow::Borrowed(self));
        }
        let identity = FilesystemRootId(layerfs_content::ObjectId::from_bytes(&root)?);
        Ok(std::borrow::Cow::Owned(self.rebind(identity)?))
    }
    /// The inode table of the root checked at open. The root is immutable,
    /// so no lookup acquires or decodes that object again.
    pub(crate) fn table(&self) -> InodeTable {
        InodeTable {
            root: self.root.inode_table(),
            root_serial: self.root.root_inode().serial(),
        }
    }
    pub fn child(&self, parent: u64, name: &PathName) -> ContentResult<Resolved> {
        self.inode(self.child_serial(parent, name)?)
    }
    /// The serial `name` binds in the base directory `parent`.
    pub(crate) fn child_serial(&self, parent: u64, name: &PathName) -> ContentResult<u64> {
        let directory = self.inode(parent)?.value;
        if directory.kind != InodeKind::Directory {
            return Err(ContentError::WrongLogicalRole);
        }
        let found = lookup_counted(
            self.client.as_ref(),
            DirectoryRoot(directory.content_root),
            name,
            &mut DirectoryReadWork::default(),
        )?;
        found.ok_or(ContentError::PathNotFound)
    }
    /// Remembers, with one length demand, the lengths of the regular file
    /// `first` and of the regular files listed after `name` in the base
    /// directory `parent`, starting with [`SIBLING_LENGTHS`] siblings (#356 F-032).
    /// A tree walk looks names up in listing order, so their stats then come
    /// from memory instead of one Store demand per file. Bounded by the
    /// window and by the cache's own allowance; nothing is held otherwise.
    /// A look for a name before the one looked for last takes the whole page of
    /// that name instead ([`crate::base::walk::Folders`]): those after it are
    /// known, and no page is walked again for each of its files.
    pub(crate) fn provide_sibling_lengths(
        &self,
        parent: u64,
        name: &PathName,
        first: Resolved,
    ) -> WorkspaceResult<()> {
        self.look_at_files(parent);
        let directory = self.inode(parent)?.value;
        let dir_root = DirectoryRoot(directory.content_root);
        let guessing = self.client.guessing();
        let only_first = || self.client.provide_lengths(&[first.value.content_root]);
        let multi_leaf = !self.client.is_resident()
            && self.client.cache_capacity() >= SIBLING_PREFETCH_MIN_CACHE
            && root_shape(self.in_memory().client().as_ref(), dir_root)
                .is_ok_and(|(level, _)| level > 0);
        let dir_key = (self.identity.0, parent);
        let back = match !self.client.is_resident()
            && self.client.cache_capacity() >= SIBLING_PREFETCH_MIN_CACHE
        {
            true => (self.client.state()?.folders).look(dir_key, name.as_bytes()),
            false => None,
        };
        let multi_leaf = multi_leaf && back.is_none();
        let scan = if multi_leaf {
            self.client
                .state()?
                .scans
                .check_sibling_miss(dir_key, name.as_bytes())
        } else {
            SiblingScan::Reset
        };
        let (streak, mut prefetched_until) = match scan {
            SiblingScan::Sequential {
                streak,
                prefetched_until,
            } => (streak, prefetched_until),
            SiblingScan::CheckAfter {
                last_end,
                streak,
                prefetched_until,
            } => {
                let close = self
                    .in_memory()
                    .list_after_bytes(parent, Some(&last_end), SEQUENTIAL_GAP_CHECK, 4096)
                    .is_ok_and(|gap| {
                        gap.entries
                            .iter()
                            .any(|(entry, _)| entry.as_bytes() == name.as_bytes())
                    });
                if close {
                    (streak, prefetched_until)
                } else {
                    (0, None)
                }
            }
            SiblingScan::Reset => (0, None),
        };
        let (window_entries, window_bytes, ahead) = match streak {
            0 => (SIBLING_LENGTHS, SIBLING_BYTES, false),
            1 => (SEQUENTIAL_SIBLING_FIRST, SEQUENTIAL_SIBLING_BYTES, true),
            _ => (SEQUENTIAL_SIBLING_MAX, SEQUENTIAL_SIBLING_BYTES, true),
        };
        let mut took = None;
        let page = if let Some(seen) = &back {
            leaves_of(
                guessing.as_ref(),
                dir_root,
                name,
                seen.more(),
                |branch, place| seen.holds(branch, place),
                &mut DirectoryReadWork::default(),
            )
            .map(|leaves| {
                took = leaves.places;
                ListingPage {
                    entries: leaves.entries,
                    continuation: None,
                }
            })
        } else if ahead {
            list_after_bytes_ahead(
                guessing.as_ref(),
                dir_root,
                Some(name.as_bytes()),
                window_entries,
                window_bytes,
                &mut DirectoryReadWork::default(),
            )
        } else {
            list_after(
                guessing.as_ref(),
                dir_root,
                Some(name),
                window_entries,
                window_bytes,
                &mut DirectoryReadWork::default(),
            )
        };
        // All names beside the resolved file are guesses. Never reissue a
        // failed window, even if it contained an inode we would warm next.
        let Ok(page) = page else {
            return only_first();
        };
        let serials: Vec<u64> = page.entries.iter().map(|(_, serial)| *serial).collect();
        let table = self.table();
        let Ok(values) = lookup_many(
            guessing.as_ref(),
            table,
            &serials,
            &mut InodeReadWork::default(),
        ) else {
            return only_first();
        };
        if ahead {
            let crossed = match (&prefetched_until, page.entries.last()) {
                (None, _) => true,
                (Some(until), Some((last, _))) => last.as_bytes() > until.as_slice(),
                (Some(until), None) => name.as_bytes() > until.as_slice(),
            };
            if crossed {
                let from = page
                    .entries
                    .last()
                    .map_or(name.as_bytes(), |(last, _)| last.as_bytes());
                if let Some(until) = self.warm_directory_inodes(parent, Some(from)) {
                    prefetched_until = Some(until);
                }
            }
        }
        if multi_leaf {
            let last_end = page.entries.last().map(|(n, _)| n.as_bytes().to_vec());
            let expected_next = if page.continuation.is_some() {
                last_end.as_deref().and_then(|cursor| {
                    self.in_memory()
                        .list_after_bytes(parent, Some(cursor), 1, 512)
                        .ok()
                        .and_then(|next| {
                            next.entries
                                .into_iter()
                                .next()
                                .map(|(n, _)| n.as_bytes().to_vec())
                        })
                })
            } else {
                None
            };
            self.client.state()?.scans.record_sibling_window(
                dir_key,
                streak,
                last_end,
                expected_next,
                prefetched_until,
            );
        }
        if let Some((branch, places)) = took {
            (self.client.state()?.folders).took(dir_key, branch, &places);
        }
        let mut roots = vec![first.value.content_root];
        let mut siblings = Vec::new();
        if first.value.namespace_ref_count == 1 {
            siblings.push(Sibling {
                name: name.as_bytes(),
                serial: first.serial,
                root: first.value.content_root,
            });
        }
        for ((name, serial), value) in page.entries.iter().zip(values) {
            if let Some(value) = value {
                self.client.remember_inode(table.root, *serial, value);
            }
            let Some(value) = value.filter(|value| value.kind == InodeKind::RegularFile) else {
                continue;
            };
            roots.push(value.content_root);
            if value.namespace_ref_count == 1 && *serial != first.serial {
                siblings.push(Sibling {
                    name: name.as_bytes(),
                    serial: *serial,
                    root: value.content_root,
                });
            }
        }
        self.client
            .load_lengths(&roots, Some(first.value.content_root))?;
        self.client
            .remember_siblings((self.identity.0, parent), &siblings)
    }
    /// [`Self::provide_sibling_lengths`] for one looked-up base child that is
    /// a regular file whose length is not remembered yet.
    pub(crate) fn sibling_lengths_for(
        &self,
        parent: u64,
        name: &PathName,
        found: &Resolved,
    ) -> WorkspaceResult<()> {
        if found.value.kind == InodeKind::RegularFile
            && !self.client.remembers_length(found.value.content_root)
        {
            self.provide_sibling_lengths(parent, name, *found)?;
        }
        Ok(())
    }
    /// A serial the table does not hold is a logical absence.
    /// A value a walk of this table already checked is answered from the
    /// cache's inode memo, without walking the pages again.
    pub fn inode(&self, serial: u64) -> ContentResult<Resolved> {
        self.known(serial).map(|(found, _)| found)
    }
    /// [`Self::inode`] with the extent an earlier stat derived from it.
    pub(crate) fn known(&self, serial: u64) -> ContentResult<(Resolved, Option<Extent>)> {
        let table = self.table();
        if let Some((value, extent)) = self.client.remembered_inode(table.root, serial) {
            return Ok((Resolved { serial, value }, extent));
        }
        let work = &mut InodeReadWork::default();
        let value = lookup(self.client.as_ref(), table, serial, work)?;
        let value = value.ok_or(ContentError::PathNotFound)?;
        self.client.remember_inode(table.root, serial, value);
        Ok((Resolved { serial, value }, None))
    }
    /// The extent of one inode of this base, derived from its content root
    /// through this view's client and remembered with its value. A memory-only
    /// client answers what is resident and fails otherwise.
    pub(crate) fn extent(&self, found: Resolved) -> WorkspaceResult<Extent> {
        let Resolved { serial, value } = found;
        let extent = match value.kind {
            InodeKind::RegularFile => {
                self.lengths_from(serial, value.content_root)?;
                Extent::Length(crate::FileLengths::file_length(
                    self.client.as_ref(),
                    value.content_root,
                )?)
            }
            InodeKind::Symlink => Extent::Length(self.link_length(value)?),
            InodeKind::Directory => Extent::Entries(self.entries(value)?),
        };
        self.client
            .remember_extent(self.table().root, serial, extent);
        Ok(extent)
    }
    /// Asks for the length of the regular file `serial` with content `root`
    /// together with those of the files after it in its leaf of the inode
    /// table, at most [`SIBLING_LENGTHS`] in one demand. A walk repeated by
    /// inode number looks nothing up, so no directory window
    /// ([`Self::provide_sibling_lengths`]) covers the lengths that gave way to
    /// file bodies since; an import numbers files in listing order, so this
    /// one does. Only the requested length can fail this stat individually.
    fn lengths_from(&self, serial: u64, root: ObjectId) -> WorkspaceResult<()> {
        if !self.client.asks_more_lengths_with(root) {
            return Ok(());
        }
        let work = &mut InodeReadWork::default();
        let before = serial.checked_sub(1);
        let Ok(rows) = rows_after(self.client.guessing().as_ref(), self.table(), before, work)
        else {
            return Ok(());
        };
        let roots: Vec<_> = rows
            .iter()
            .filter(|(_, value)| value.kind == InodeKind::RegularFile)
            .map(|(_, value)| value.content_root)
            .take(SIBLING_LENGTHS)
            .collect();
        self.client.load_lengths(&roots, Some(root))
    }
    /// The regular files with these inode numbers, in order, their lengths
    /// remembered, asked for in one demand where they were not. Their rows are
    /// on the pages the reads of a run come to next. Both only guess: an object
    /// they cannot read is no failure of the read they are asked for with.
    fn numbered(&self, numbers: Range<u64>) -> Vec<(u64, ObjectId)> {
        let client = self.client.guessing();
        let work = &mut InodeReadWork::default();
        let mut files = Vec::new();
        let mut next = numbers.start;
        while next < numbers.end {
            let after = next.checked_sub(1);
            let Ok(rows) = rows_after(client.as_ref(), self.table(), after, work) else {
                return Vec::new();
            };
            let Some((last, _)) = rows.last() else {
                break;
            };
            next = last + 1;
            let regular = rows.iter().filter(|(serial, value)| {
                *serial < numbers.end && value.kind == InodeKind::RegularFile
            });
            files.extend(regular.map(|(serial, value)| (*serial, value.content_root)));
        }
        let roots: Vec<ObjectId> = files.iter().map(|(_, root)| *root).collect();
        let _ = client.provide_lengths(&roots);
        files
    }
    fn link_length(&self, value: InodeValue) -> ContentResult<u64> {
        let target = self.client.read_canonical_shared(value.content_root)?;
        Ok(SymlinkTarget::decode(&target)?.as_bytes().len() as u64)
    }
    /// The values of `serials`, each level of the inode table one demand
    /// wave for all of them (`lookup_many`); a serial the table does not
    /// hold is `None` (#818 W5).
    pub fn values(&self, serials: &[u64]) -> ContentResult<Vec<Option<InodeValue>>> {
        let work = &mut InodeReadWork::default();
        lookup_many(self.client.as_ref(), self.table(), serials, work)
    }
    /// [`Self::values`] that lends each value it finds with the index of its
    /// serial, in serial order.
    pub(crate) fn visit_values(
        &self,
        serials: &[u64],
        each: impl FnMut(usize, &InodeValue),
    ) -> ContentResult<()> {
        let (limit, work) = (serials.len(), &mut InodeReadWork::default());
        visit_many(
            self.client.as_ref(),
            self.table(),
            serials,
            limit,
            work,
            each,
        )
    }
    /// Serials one planned level's inode wave asks for (#818 W6), as many
    /// as a listed page's (`PAGE_ROWS`).
    pub const PLAN_SERIALS: usize = 1_024;
    /// One level of a planned path walk (#818 W6): the root pages of the
    /// directories in `wanted` as one grouped demand (`root_shapes`), its
    /// names looked up in them (a name below a root page descends as
    /// [`Self::child`] does), and one inode wave for the children found. Per
    /// directory, per name: the child's serial and value, or `None`. The
    /// reads fill the client's caches; a later lookup gives its own answer.
    /// At most `MAXIMUM_READ_DEMANDS` directories and
    /// [`Self::PLAN_SERIALS`] names.
    pub fn plan_level(
        &self,
        wanted: &[(InodeValue, Vec<PathName>)],
    ) -> ContentResult<Vec<Vec<Planned>>> {
        let client = self.client.as_ref();
        let roots: Vec<DirectoryRoot> = wanted
            .iter()
            .map(|(directory, _)| DirectoryRoot(directory.content_root))
            .collect();
        let _shapes = root_shapes(client, &roots)?;
        let work = &mut DirectoryReadWork::default();
        let (mut found, mut serials) = (Vec::new(), Vec::new());
        for ((_, names), root) in wanted.iter().zip(roots) {
            let names = names_in(client, root, names, work)?;
            found.push((serials.len(), names));
            serials.extend(found[found.len() - 1].1.iter().flatten());
        }
        let values = self.values(&serials)?;
        Ok(found
            .into_iter()
            .map(|(start, names)| {
                let mut next = start;
                (names.into_iter())
                    .map(|serial| {
                        let value = values[next..].first().copied().flatten();
                        next += usize::from(serial.is_some());
                        Some((serial?, value?))
                    })
                    .collect()
            })
            .collect())
    }
    pub fn list(
        &self,
        serial: u64,
        after: Option<&PathName>,
        entries: usize,
        bytes: usize,
    ) -> ContentResult<DirectoryListing> {
        let value = self.inode(serial)?.value;
        if value.kind != InodeKind::Directory {
            return Err(ContentError::WrongLogicalRole);
        }
        list_after(
            self.client.as_ref(),
            DirectoryRoot(value.content_root),
            after,
            entries,
            bytes,
            &mut DirectoryReadWork::default(),
        )
    }
    pub fn list_after_bytes(
        &self,
        serial: u64,
        after: Option<&[u8]>,
        entries: usize,
        bytes: usize,
    ) -> ContentResult<DirectoryListing> {
        let value = self.inode(serial)?.value;
        if value.kind != InodeKind::Directory {
            return Err(ContentError::WrongLogicalRole);
        }
        let root = DirectoryRoot(value.content_root);
        let work = &mut DirectoryReadWork::default();
        let sequential = after.is_some_and(|cursor| !cursor.is_empty())
            && entries >= LIST_AHEAD_MIN_ENTRIES
            && bytes >= LIST_AHEAD_MIN_BYTES;
        if sequential
            && !self.client.is_resident()
            && self.client.cache_capacity() >= SIBLING_PREFETCH_MIN_CACHE
        {
            list_after_bytes_ahead(self.client.as_ref(), root, after, entries, bytes, work)
        } else {
            layerfs_content::filesystem::tree::directory::read::list_after_bytes(
                self.client.as_ref(),
                root,
                after,
                entries,
                bytes,
                work,
            )
        }
    }
    /// Bindings recorded by a directory's root page: one authenticated object,
    /// no listing. This is the exact base entry count of that directory.
    pub fn entries(&self, value: InodeValue) -> ContentResult<u64> {
        if value.kind != InodeKind::Directory {
            return Err(ContentError::WrongLogicalRole);
        }
        Ok(layerfs_content::filesystem::tree::directory::root_shape(
            self.client.as_ref(),
            layerfs_content::filesystem::DirectoryRoot(value.content_root),
        )?
        .1)
    }
    pub fn readlink(&self, serial: u64) -> ContentResult<SymlinkTarget> {
        let value = self.inode(serial)?.value;
        if value.kind != InodeKind::Symlink {
            return Err(ContentError::WrongLogicalRole);
        }
        SymlinkTarget::decode(&self.client.read_canonical_shared(value.content_root)?)
    }
    pub fn stat(&self, serial: u64) -> WorkspaceResult<BaseStat> {
        self.stat_with_lengths(serial, self.client.as_ref())
    }
    /// Explicit scoped owning metadata port; no payload classification fallback.
    pub fn stat_with_lengths(
        &self,
        serial: u64,
        lengths: &dyn crate::FileLengths,
    ) -> WorkspaceResult<BaseStat> {
        self.stat_resolved_with_lengths(self.inode(serial)?, lengths)
    }
    /// The checked portable mode and mtime of one inode value.
    pub(crate) fn portable(&self, value: InodeValue) -> ContentResult<PortableMetadata> {
        self.client.portable(value.metadata_root, value.kind)
    }
    /// Complete stat from the child already authenticated in this base.
    pub(crate) fn stat_resolved_with_lengths(
        &self,
        resolved: Resolved,
        lengths: &dyn crate::FileLengths,
    ) -> WorkspaceResult<BaseStat> {
        let Resolved { serial, value } = resolved;
        let metadata = self.portable(value)?;
        let logical_len = match value.kind {
            InodeKind::RegularFile => lengths.file_length(value.content_root)?,
            InodeKind::Symlink => self.link_length(value)?,
            InodeKind::Directory => 0,
        };
        Ok(BaseStat {
            serial,
            value,
            metadata,
            logical_len,
        })
    }
    /// One inode's value, remembered length, and (for a regular file) resident
    /// whole-file slice (`<= 64 KiB`), acquiring `CanonicalCache::state` once.
    pub(crate) fn resident_value_length_and_slice(
        &self,
        serial: u64,
        offset: u64,
        length: u32,
    ) -> ResidentSlice {
        let Ok((found, known)) = self.known(serial) else {
            return (None, None, Ok(None));
        };
        if found.value.kind != InodeKind::RegularFile {
            return (Some(found.value), None, Ok(None));
        }
        let known_length = match known {
            Some(Extent::Length(len)) => Some(len),
            _ => None,
        };
        let (remembered, slice) = self.client.resident_length_and_slice(
            (self.identity.0, serial),
            found.value.content_root,
            known_length,
            offset,
            length,
        );
        if known_length.is_none() {
            if let Some(len) = remembered {
                self.client
                    .remember_extent(self.table().root, serial, Extent::Length(len));
            }
        }
        (Some(found.value), remembered, slice)
    }
    /// A range of a resident whole-file payload (`<= 64 KiB`), as a slice of
    /// the cached body, when this view uses a memory-only client. Returns
    /// `Ok(None)` when absent, oversized, or chunked; errors propagate.
    pub(crate) fn resident_whole_file(
        &self,
        serial: u64,
        value: InodeValue,
        offset: u64,
        length: u32,
    ) -> ContentResult<Option<(SharedSlice, u64)>> {
        if value.kind != InodeKind::RegularFile || length > 128 * 1024 {
            return Ok(None);
        }
        self.client.resident_whole_file_slice(
            (self.identity.0, serial),
            value.content_root,
            offset,
            length,
        )
    }
    /// Plans a bounded file read, clamps EOF and retains its immutable source.
    pub fn plan_read(&self, serial: u64, offset: u64, length: u32) -> ContentResult<BaseRead> {
        if length > 128 * 1024 {
            return Err(ContentError::BoundedCapacityExceeded {
                what: "base read window",
                limit: 128 * 1024,
                actual: u64::from(length),
            });
        }
        self.plan_file(serial, self.inode(serial)?.value, offset, length)
    }
    /// The same plan for an inode value already resolved in this base.
    pub(crate) fn plan_file(
        &self,
        serial: u64,
        value: InodeValue,
        offset: u64,
        length: u32,
    ) -> ContentResult<BaseRead> {
        let batched = if value.kind == InodeKind::RegularFile && offset == 0 && length > 0 {
            let binding = (self.identity.0, serial);
            let numbered = |numbers| self.numbered(numbers);
            self.client
                .sibling_file_root(binding, value.content_root, numbered)?
        } else {
            None
        };
        let file = match batched {
            Some(canonical) => FileView::from_canonical(value.content_root, canonical)?,
            None => self.file(value)?,
        };
        let start = offset.min(file.logical_len());
        let end = start
            .saturating_add(u64::from(length))
            .min(file.logical_len());
        Ok(BaseRead {
            client: self.client.clone(),
            file,
            start,
            end,
        })
    }
}
/// One committed regular file named by its content root alone: the source a
/// reference piece names, whichever base bound that file.
pub struct BaseContent {
    client: Arc<CanonicalClient>,
    file: FileView,
}
impl BaseView {
    /// Opens committed file content by its root: one authenticated object
    /// through this view's client and no namespace lookup.
    pub fn content(&self, root: [u8; 32]) -> ContentResult<BaseContent> {
        let root = layerfs_content::ObjectId::from_bytes(&root)?;
        let file = Timing::disabled("base.content", |scope| {
            FileView::open(self.client.as_ref(), root, scope.child("file"))
        })
        .0?;
        Ok(BaseContent {
            client: self.client.clone(),
            file,
        })
    }
}
impl BaseContent {
    pub fn root(&self) -> [u8; 32] {
        self.file.root().to_bytes()
    }
    pub fn length(&self) -> u64 {
        self.file.logical_len()
    }
    /// The mapping root of content in chunks; none for a whole-file payload.
    pub(crate) fn state(&self) -> ContentResult<Option<FileState>> {
        self.file.file_state()
    }
    /// Appends exactly `length` committed bytes from `offset`. A range that
    /// passes the end of the content is an error, never zeros.
    pub fn read(&self, offset: u64, length: u64, sink: &mut dyn Write) -> ContentResult<()> {
        let end = offset
            .checked_add(length)
            .ok_or(ContentError::LengthOverflow)?;
        Timing::disabled("base.content", |scope| {
            self.file
                .read_range(self.client.as_ref(), offset..end, sink, scope)
        })
        .0
    }
}
impl BaseRead {
    pub fn length(&self) -> u64 {
        self.end - self.start
    }
    /// The immutable file's total logical length, including bytes outside this range.
    pub(crate) fn logical_len(&self) -> u64 {
        self.file.logical_len()
    }
    /// Streams the already planned range; a failed sink may contain partial data.
    /// A read of chunked content goes through its stream
    /// ([`CanonicalClient::read_streamed`]): it continues the stream's kept
    /// mapping walk, and its stream reads ahead into the cache, in this read
    /// or behind it. A failure of a read-ahead made in this read fails it
    /// like any other Store failure.
    pub fn emit(&self, sink: &mut dyn Write) -> ContentResult<()> {
        let range = self.start..self.end;
        Timing::disabled("base.read", |scope| match self.chunked() {
            Some(state) => {
                let read = |walk: &mut ReadStream| {
                    walk.read(self.client.as_ref(), range.clone(), sink, scope)
                };
                self.client
                    .read_streamed(state, self.file.root(), range.clone(), read)
            }
            None => self
                .file
                .read_range(self.client.as_ref(), range, sink, scope),
        })
        .0
    }
    /// The planned range as one reply body (#393), read as [`Self::emit`]
    /// reads it. One demanded range is retained as its shared body; several
    /// are flattened once for the reply.
    pub fn shared(&self) -> ContentResult<SharedSlice> {
        match self.read_reply()? {
            ReplyBytes::Shared(data) => Ok(data),
            ReplyBytes::Vec(data) => Ok(data.into()),
        }
    }
    /// Like [`Self::shared`], keeping a flattened multi-slice reply unshared
    /// in a `Vec<u8>` instead of wrapping it in an `Arc`.
    pub(crate) fn read_reply(&self) -> ContentResult<ReplyBytes> {
        let range = self.start..self.end;
        let mut slices = Timing::disabled("base.read", |scope| match self.chunked() {
            Some(state) => {
                let mut slices = Vec::new();
                let read = |walk: &mut ReadStream| {
                    walk.read_shared(self.client.as_ref(), range.clone(), &mut slices, scope)
                };
                self.client
                    .read_streamed(state, self.file.root(), range.clone(), read)?;
                Ok(slices)
            }
            None => self
                .file
                .read_shared_range(self.client.as_ref(), range, scope),
        })
        .0?;
        if slices.len() == 1 {
            return slices
                .pop()
                .map(ReplyBytes::Shared)
                .ok_or(ContentError::InvalidRecord("shared reply"));
        }
        let mut data = Vec::with_capacity(self.length() as usize);
        for slice in slices {
            data.extend_from_slice(slice.as_slice());
        }
        Ok(ReplyBytes::Vec(data))
    }
    /// The mapping of a nonempty planned range of chunked content.
    fn chunked(&self) -> Option<FileState> {
        if self.start == self.end {
            return None;
        }
        self.file.file_state().ok().flatten()
    }
}

/// Reply bytes that stay shared on cache/single-slice hits and avoid `Arc`
/// allocation on unshared single-use buffers.
pub(crate) enum ReplyBytes {
    Shared(SharedSlice),
    Vec(Vec<u8>),
}
impl ReplyBytes {
    pub(crate) fn as_slice(&self) -> &[u8] {
        match self {
            Self::Shared(data) => data.as_slice(),
            Self::Vec(data) => data.as_slice(),
        }
    }
}
