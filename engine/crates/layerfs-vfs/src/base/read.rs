//! Demand reads through current public content APIs, without a base-tree mirror.
use crate::{base::streams::Sibling, CanonicalClient, WorkspaceResult};
use layerfs_content::filesystem::tree::attribute::PortableMetadata;
use layerfs_content::filesystem::tree::directory::read::{
    list_after, lookup_counted, lookup_many as names_in, root_shapes, DirectoryReadWork,
};
use layerfs_content::filesystem::tree::inode::{lookup, lookup_many, InodeReadWork, InodeTable};
use layerfs_content::filesystem::{
    DirectoryListing, DirectoryRoot, FilesystemRead, FilesystemRoot, FilesystemRootId, InodeScope,
    PathName, Resolved, SymlinkTarget,
};
use layerfs_content::object::inode_leaf::{InodeKind, InodeValue};
use layerfs_content::{AuthenticatedObjects, ContentError, ContentResult, FileView};
use layerfs_telemetry::timer::Timing;
use std::{io::Write, sync::Arc};

/// Directory entries after a looked-up file whose lengths one demand
/// remembers with its own (#356 F-032).
pub(crate) const SIBLING_LENGTHS: usize = 128;
/// Encoded listing bytes of that window. One row is at most 265 bytes.
const SIBLING_BYTES: usize = 64 * 1024;

/// A planned name's serial and value, if its directory binds it (#818 W6).
pub type Planned = Option<(u64, InodeValue)>;
/// Immutable binding whose identity remains valid across later local installs.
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
        self.inode(found.ok_or(ContentError::PathNotFound)?.1)
    }
    /// Remembers, with one length demand, the lengths of the regular file
    /// `first` and of the regular files listed after `name` in the base
    /// directory `parent`, at most [`SIBLING_LENGTHS`] of them (#356 F-032).
    /// A tree walk looks names up in listing order, so their stats then come
    /// from memory instead of one Store demand per file. Bounded by the
    /// window and by the cache's own allowance; nothing is held otherwise.
    pub(crate) fn provide_sibling_lengths(
        &self,
        parent: u64,
        name: &PathName,
        first: Resolved,
    ) -> WorkspaceResult<()> {
        let directory = self.inode(parent)?.value;
        let page = list_after(
            self.client.as_ref(),
            DirectoryRoot(directory.content_root),
            Some(name),
            SIBLING_LENGTHS,
            SIBLING_BYTES,
            &mut DirectoryReadWork::default(),
        )?;
        let serials: Vec<u64> = page.entries.iter().map(|(_, serial)| *serial).collect();
        let mut roots = vec![first.value.content_root];
        let mut siblings = Vec::new();
        if first.value.namespace_ref_count == 1 {
            siblings.push(Sibling {
                name: name.as_bytes(),
                serial: first.serial,
                root: first.value.content_root,
            });
        }
        let work = &mut InodeReadWork::default();
        let table = self.table();
        let values = lookup_many(self.client.as_ref(), table, &serials, work)?;
        for ((name, serial), value) in page.entries.iter().zip(values) {
            if let Some(value) = value {
                self.client.remember_inode(table.root, *serial, value);
            }
            let Some(value) = value.filter(|value| value.kind == InodeKind::RegularFile) else {
                continue;
            };
            roots.push(value.content_root);
            if value.namespace_ref_count == 1 {
                siblings.push(Sibling {
                    name: name.as_bytes(),
                    serial: *serial,
                    root: value.content_root,
                });
            }
        }
        self.client
            .provide_lengths_in_directory((self.identity.0, parent), &roots, &siblings)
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
        let table = self.table();
        if let Some(value) = self.client.remembered_inode(table.root, serial) {
            return Ok(Resolved { serial, value });
        }
        let work = &mut InodeReadWork::default();
        let value = lookup(self.client.as_ref(), table, serial, work)?;
        if let Some(value) = value {
            self.client.remember_inode(table.root, serial, value);
        }
        Ok(Resolved {
            serial,
            value: value.ok_or(ContentError::PathNotFound)?,
        })
    }
    /// The values of `serials`, each level of the inode table one demand
    /// wave for all of them (`lookup_many`); a serial the table does not
    /// hold is `None` (#818 W5).
    pub fn values(&self, serials: &[u64]) -> ContentResult<Vec<Option<InodeValue>>> {
        let work = &mut InodeReadWork::default();
        lookup_many(self.client.as_ref(), self.table(), serials, work)
    }
    /// Serials one planned level's inode wave asks for (#818 W6), as many
    /// as a listed page's (`PAGE_ROWS`): the caller's names, and the
    /// children of the directories whose counts the level derives while
    /// they fit.
    pub const PLAN_SERIALS: usize = 1_024;
    /// One level of a planned path walk (#818 W6): the root pages of the
    /// directories in `wanted` as one grouped demand (`root_shapes`), its
    /// names looked up in them (a name below a root page descends as
    /// [`Self::child`] does), and one inode wave for the children found and,
    /// of each directory whose root page holds all its entries and whose
    /// child-directory count is not remembered, all its children, whose
    /// count it then remembers as [`Self::subdirs`] derives it. That is the
    /// wave a full stat of the directory reads, once for the level. Per
    /// directory, per name: the child's serial and value, or `None`. The
    /// reads fill the client's caches; a later lookup gives its own answer.
    /// At most `MAXIMUM_READ_DEMANDS` directories and
    /// [`Self::PLAN_SERIALS`] names; a directory's children join the wave
    /// only while it stays within that bound.
    pub fn plan_level(
        &self,
        wanted: &[(InodeValue, Vec<PathName>)],
    ) -> ContentResult<Vec<Vec<Planned>>> {
        let client = self.client.as_ref();
        let roots: Vec<DirectoryRoot> = wanted
            .iter()
            .map(|(directory, _)| DirectoryRoot(directory.content_root))
            .collect();
        let shapes = root_shapes(client, &roots)?;
        let work = &mut DirectoryReadWork::default();
        let (mut found, mut serials, mut listed) = (Vec::new(), Vec::new(), Vec::new());
        for (((_, names), root), (level, count)) in wanted.iter().zip(roots).zip(shapes) {
            let names = names_in(client, root, names, work)?;
            found.push((serials.len(), names));
            serials.extend(found[found.len() - 1].1.iter().flatten());
            let fits = serials.len() as u64 + count <= Self::PLAN_SERIALS as u64;
            if level != 0 || count == 0 || !fits || client.is_resident() {
                continue;
            }
            if client.directory_count(root.0)?.is_some() {
                continue;
            }
            let page = list_after(client, root, None, count as usize, usize::MAX, work)?;
            if page.continuation.is_none() && page.entries.len() as u64 == count {
                listed.push((root.0, serials.len(), page.entries.len()));
                serials.extend(page.entries.iter().map(|(_, serial)| *serial));
            }
        }
        let values = self.values(&serials)?;
        for (root, start, length) in listed {
            let mut count = 0_u64;
            for value in &values[start..start + length] {
                let value = value.ok_or(ContentError::InvalidRecord("bound inode is absent"))?;
                count += u64::from(value.kind == InodeKind::Directory);
            }
            client.remember_directory_count(root, count)?;
        }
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

    /// Bounded 2-level foreground metadata + small-file warmup for remote
    /// PostgreSQL mounts (#384). Runs on the mount's already-open PG reader
    /// (zero extra connections), batching root + top-level directories, inode
    /// values, file lengths, portable attributes, and small files (<= 32 KiB,
    /// <= 256 KiB total) in ~4 PG waves instead of 20+ serial FUSE RTTs.
    pub fn warm_remote_tree(&self) -> WorkspaceResult<()> {
        const WARM_MAX_DIRS: usize = 16;
        const WARM_MAX_ENTRIES: usize = 64;
        const WARM_MAX_SERIALS: usize = 192;
        const WARM_SMALL_FILE_BYTES: u64 = 32 * 1024;
        const WARM_TOTAL_SMALL_BYTES: u64 = 256 * 1024;

        let table = self.table();
        let root_serial = self.root.root_inode().serial();
        let top = self.list(root_serial, None, WARM_MAX_ENTRIES, 64 * 1024)?;
        if top.entries.is_empty() {
            return Ok(());
        }
        let top_serials: Vec<u64> = top.entries.iter().map(|(_, s)| *s).collect();
        let top_values = self.values(&top_serials)?;

        let mut child_dirs: Vec<(u64, layerfs_content::ObjectId)> = Vec::new();
        let mut dir_roots: Vec<layerfs_content::ObjectId> = Vec::new();
        let mut root_files: Vec<(Vec<u8>, u64, InodeValue)> = Vec::new();

        for ((name, serial), value) in top.entries.into_iter().zip(top_values) {
            let Some(value) = value else {
                continue;
            };
            self.client.remember_inode(table.root, serial, value);
            match value.kind {
                InodeKind::Directory if child_dirs.len() < WARM_MAX_DIRS => {
                    child_dirs.push((serial, value.content_root));
                    dir_roots.push(value.content_root);
                }
                InodeKind::RegularFile => {
                    root_files.push((name.as_bytes().to_vec(), serial, value));
                }
                _ => {}
            }
        }

        // Wave 1: fetch all level-1 child directory root pages in ONE PG batch.
        if !dir_roots.is_empty() {
            dir_roots.sort_unstable();
            dir_roots.dedup();
            let _ = self.client.read_canonical_batch(&dir_roots);
        }

        // List level-2 entries from the warmed directory pages (0 PG RTTs).
        let mut dir_listings: Vec<(u64, Vec<(PathName, u64)>)> = Vec::new();
        let mut level2_serials: Vec<u64> = Vec::new();
        let mut work = DirectoryReadWork::default();
        for (dir_serial, dir_root) in child_dirs {
            if level2_serials.len() >= WARM_MAX_SERIALS {
                break;
            }
            if let Ok(page) = list_after(
                self.client.as_ref(),
                DirectoryRoot(dir_root),
                None,
                WARM_MAX_ENTRIES,
                64 * 1024,
                &mut work,
            ) {
                let take = WARM_MAX_SERIALS - level2_serials.len();
                let entries: Vec<_> = page.entries.into_iter().take(take).collect();
                for (_, s) in &entries {
                    level2_serials.push(*s);
                }
                dir_listings.push((dir_serial, entries));
            }
        }

        // Wave 2: resolve ALL level-2 inode values in ONE batched `lookup_many`.
        type WarmDirEntry = (Vec<u8>, u64, InodeValue);
        let mut per_dir_files: Vec<(u64, Vec<WarmDirEntry>)> = Vec::new();
        if !root_files.is_empty() {
            per_dir_files.push((root_serial, root_files));
        }
        if !level2_serials.is_empty() {
            let l2_values = self.values(&level2_serials)?;
            let mut idx = 0usize;
            for (dir_serial, entries) in dir_listings {
                let mut files = Vec::new();
                for (name, serial) in entries {
                    if let Some(Some(value)) = l2_values.get(idx).copied() {
                        self.client.remember_inode(table.root, serial, value);
                        if value.kind == InodeKind::RegularFile {
                            files.push((name.as_bytes().to_vec(), serial, value));
                        }
                    }
                    idx += 1;
                }
                if !files.is_empty() {
                    per_dir_files.push((dir_serial, files));
                }
            }
        }

        // Wave 3: fetch ALL regular-file lengths in ONE batched PG `locate`
        // and register per-directory sibling tables in `Streams`.
        let mut all_file_roots: Vec<layerfs_content::ObjectId> = Vec::new();
        for (_, files) in &per_dir_files {
            for (_, _, value) in files {
                all_file_roots.push(value.content_root);
            }
        }
        if !all_file_roots.is_empty() {
            self.client.provide_lengths_in_directory(
                (self.identity.0, root_serial),
                &all_file_roots,
                &[],
            )?;
            for (dir_serial, files) in &per_dir_files {
                let siblings: Vec<Sibling<'_>> = files
                    .iter()
                    .filter(|(_, _, v)| v.namespace_ref_count == 1)
                    .map(|(name, serial, v)| Sibling {
                        name: name.as_slice(),
                        serial: *serial,
                        root: v.content_root,
                    })
                    .collect();
                if !siblings.is_empty() {
                    let _ = self.client.provide_lengths_in_directory(
                        (self.identity.0, *dir_serial),
                        &[],
                        &siblings,
                    );
                }
            }
        }

        // Wave 4: fetch ALL portable metadata roots + small whole-files (<= 32 KiB,
        // capped at 256 KiB total) in ONE batched PG query. Large files (> 32 KiB,
        // e.g. rr200's 2 MiB blobs) are strictly excluded.
        let mut eager_ids: Vec<layerfs_content::ObjectId> = Vec::new();
        let mut small_bytes = 0_u64;
        for (_, files) in &per_dir_files {
            for (_, _, value) in files {
                if let Some(mroot) = value.metadata_root.root() {
                    eager_ids.push(mroot);
                }
                if let Ok(len) =
                    crate::FileLengths::file_length(self.client.as_ref(), value.content_root)
                {
                    if len > 0
                        && len <= WARM_SMALL_FILE_BYTES
                        && small_bytes + len <= WARM_TOTAL_SMALL_BYTES
                    {
                        small_bytes += len;
                        eager_ids.push(value.content_root);
                    }
                }
            }
        }
        if !eager_ids.is_empty() {
            eager_ids.sort_unstable();
            eager_ids.dedup();
            let _ = self.client.read_canonical_batch(&eager_ids);
        }
        Ok(())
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
        layerfs_content::filesystem::tree::directory::read::list_after_bytes(
            self.client.as_ref(),
            DirectoryRoot(value.content_root),
            after,
            entries,
            bytes,
            &mut DirectoryReadWork::default(),
        )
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
        SymlinkTarget::decode(&self.client.read_canonical(value.content_root)?)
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
    /// Complete stat from the child already authenticated in this base.
    pub(crate) fn stat_resolved_with_lengths(
        &self,
        resolved: Resolved,
        lengths: &dyn crate::FileLengths,
    ) -> WorkspaceResult<BaseStat> {
        let Resolved { serial, value } = resolved;
        let metadata = self.client.portable(value.metadata_root, value.kind)?;
        let logical_len = match value.kind {
            InodeKind::RegularFile => lengths.file_length(value.content_root)?,
            InodeKind::Symlink => {
                SymlinkTarget::decode(&self.client.read_canonical(value.content_root)?)?
                    .as_bytes()
                    .len() as u64
            }
            InodeKind::Directory => 0,
        };
        Ok(BaseStat {
            serial,
            value,
            metadata,
            logical_len,
        })
    }
    /// One inode's value and, for a regular file, its length, as far as this
    /// view's client answers. A memory-only client answers a resident inode
    /// and a remembered length; what it cannot answer is absent, not an error.
    pub(crate) fn extent(&self, serial: u64) -> (Option<InodeValue>, Option<u64>) {
        let Ok(value) = self.inode(serial).map(|found| found.value) else {
            return (None, None);
        };
        let length = (value.kind == InodeKind::RegularFile)
            .then(|| crate::FileLengths::file_length(self.client.as_ref(), value.content_root).ok())
            .flatten();
        (Some(value), length)
    }
    /// Single-copy slice of a resident whole-file payload (`<= 64 KiB`) when
    /// this view uses a memory-only client. Returns `Ok(None)` when absent,
    /// oversized, or chunked; errors propagate.
    pub(crate) fn resident_whole_file(
        &self,
        serial: u64,
        value: InodeValue,
        offset: u64,
        length: u32,
    ) -> ContentResult<Option<(Vec<u8>, u64)>> {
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
        if value.kind == InodeKind::RegularFile && offset == 0 && length > 0 {
            self.client
                .maybe_async_sibling_prefetch((self.identity.0, serial));
        }
        let batched = if value.kind == InodeKind::RegularFile && offset == 0 && length > 0 {
            self.client
                .sibling_file_root((self.identity.0, serial), value.content_root)?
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
    pub(crate) fn state(&self) -> ContentResult<Option<layerfs_content::file::mapping::FileState>> {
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
    /// A sequential read of chunked content first fetches ahead into the
    /// cache ([`CanonicalClient::read_through`],
    /// [`CanonicalClient::read_ahead`]) and records where that stopped;
    /// those bytes are not written. A failure there fails this read like any
    /// other Store failure.
    pub fn emit(&self, sink: &mut dyn Write) -> ContentResult<()> {
        if self.start < self.end {
            if let Ok(Some(state)) = self.file.file_state() {
                if let Some(ahead) = self.client.read_through(
                    self.file.root(),
                    self.start,
                    self.end,
                    self.file.logical_len(),
                ) {
                    let (planned, stop) = (ahead.end, self.client.read_ahead(state, ahead)?);
                    self.client
                        .read_ahead_stopped(self.file.root(), planned, self.end, stop);
                }
            }
        }
        Timing::disabled("base.read", |scope| {
            self.file
                .read_range(self.client.as_ref(), self.start..self.end, sink, scope)
        })
        .0
    }
}
