//! One call's storage read caches over its Store ports (#352 F-035): the
//! pack bodies, decoded groups and decode arena a demand leaves behind serve
//! the call's next demands, instead of each demand starting cold. The caches
//! keep the storage reader's byte bounds; the control reader hands them from
//! one call to the next, and a call that met a failure leaves none.
use crate::lookup as args;
use crate::store::{PortError, StorePorts};
use layerfs_content::{
    compare::DirectoryMemo,
    file::{mapping::FILE_STATE_CANONICAL_BYTES, FileView},
    filesystem::tree::entries::{EntryFacts, TreeTable},
    filesystem::{
        name::path::PathName,
        tree::{directory::read::lookup, pages::DirectoryRoot},
        FilesystemRootId,
    },
    object::inode_leaf::InodeKind,
    policy::WHOLE_FILE_CANONICAL_OVERHEAD,
    AuthenticatedObjects, ContentError, ContentResult, ObjectId,
};
use layerfs_protocol::sdk::SdkRefusal;
use layerfs_storage::ReadCache;
use std::{
    cell::{Cell, RefCell, RefMut},
    collections::HashMap,
    sync::Arc,
};

/// The caches are made at the call's first demand, not with the call: a
/// failure to make them is that demand's failure, so it refuses where a
/// demand's failure always did, never ahead of a lookup refusal (#818 R3
/// review).
///
/// An object a per-object read ([`AuthenticatedObjects::read_canonical_each`])
/// found missing, mismatched or undecodable keeps its error for the call
/// (#818 H5): a later demand that names it gets that error back and the
/// object is never read again, so a window read ahead of a walk refuses only
/// where the walk reaches the object, and no failed read is attempted twice.
/// The record holds at most [`MEMO`] objects: a per-object read is made
/// only while the record has room for every object it names to fail
/// ([`Cached::room`]), so every failure it meets is recorded; past that the
/// call reads ahead no more and each object is read where the call needs
/// it, once, as a point read is.
///
/// A call that plans its reads ahead (#818 H6) keeps the lengths it read per
/// file, each a length or that file's own failure, and answers a lengths
/// demand from them when it names only kept files; and it holds the roots it
/// read ahead, at most [`ROOT_BYTES`] until the next plan releases them, and
/// serves a demand from them when it names only held roots. A kept failure
/// is met where the call first asks for that file, as before.
pub struct Cached<'a> {
    ports: &'a StorePorts,
    cache: RefCell<Option<ReadCache>>,
    /// Whether a read through the caches failed.
    spoiled: Cell<bool>,
    directories: RefCell<DirectoryMemo>,
    failed: RefCell<HashMap<ObjectId, ContentError>>,
    lengths: RefCell<HashMap<ObjectId, Result<u64, Arc<PortError>>>>,
    held: RefCell<(HashMap<ObjectId, Vec<u8>>, usize)>,
}

/// Names a history call's directory memo keeps at most (#818 H3): lane C's
/// [`DirectoryMemo`], shared by a call's lone walks and its version windows.
/// Also the most objects the call's failure record and kept lengths hold.
pub const MEMO: usize = 4_096;

/// A per-object read not made: the failure record has no room for it.
pub const FULL: ContentError = ContentError::ProviderFailure {
    what: "per-object failure record full",
};

impl<'a> Cached<'a> {
    /// The call's caches over `ports`. Nothing is made yet, so this does
    /// not fail; the `Result` keeps the callers' shape.
    pub fn new(ports: &'a StorePorts) -> Result<Self, SdkRefusal> {
        Ok(Self {
            ports,
            cache: RefCell::new(None),
            spoiled: Cell::new(false),
            directories: RefCell::new(DirectoryMemo::new(MEMO)),
            failed: RefCell::new(HashMap::new()),
            lengths: RefCell::new(HashMap::new()),
            held: RefCell::new((HashMap::new(), 0)),
        })
    }

    /// A file's kept length or kept failure (#818 H6).
    pub fn length(&self, id: ObjectId) -> Option<Result<u64, Arc<PortError>>> {
        self.lengths.borrow().get(&id).cloned()
    }

    /// Reads the lengths of the `ids` not kept yet in one per-object demand
    /// and keeps each, a length or the file's own failure, while the record
    /// has room ([`MEMO`]); a failure of the demand itself refuses.
    pub fn lengths_each(&self, ids: &[ObjectId]) -> Result<(), SdkRefusal> {
        let wanted = {
            let kept = self.lengths.borrow();
            let mut wanted: Vec<ObjectId> = Vec::new();
            for id in ids {
                if !kept.contains_key(id) && !wanted.contains(id) {
                    wanted.push(*id);
                }
            }
            wanted.truncate(MEMO.saturating_sub(kept.len()));
            wanted
        };
        if wanted.is_empty() {
            return Ok(());
        }
        let each = self
            .with(|cache| self.ports.lengths_each_with(cache, &wanted))
            .map_err(args::failed)?;
        if each.len() != wanted.len() {
            return Err(args::failed("file length cardinality"));
        }
        if each.iter().any(Result::is_err) {
            self.spoiled.set(true);
        }
        self.lengths
            .borrow_mut()
            .extend(wanted.into_iter().zip(each));
        Ok(())
    }

    /// Reads the lengths of `ids` in one per-object demand without consulting
    /// or retaining them in the bounded `MEMO` map, for streaming callers whose
    /// total file count is unbounded (such as `project.export`). Callers must
    /// keep their own deferred-error record and must not mix this with `lengths_each`.
    pub fn lengths_each_wave(
        &self,
        ids: &[ObjectId],
    ) -> Result<Vec<Result<u64, Arc<PortError>>>, SdkRefusal> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let each = self
            .with(|cache| self.ports.lengths_each_with(cache, ids))
            .map_err(args::failed)?;
        if each.len() != ids.len() {
            return Err(args::failed("file length cardinality"));
        }
        if each.iter().any(Result::is_err) {
            self.spoiled.set(true);
        }
        Ok(each)
    }

    /// Reads `ids` in one per-object demand without consulting or retaining
    /// errors in the bounded `MEMO` map, for streaming callers that keep only
    /// one bounded wave in memory (such as `project.export`). Callers must keep
    /// their own deferred-error record and must not mix this with `read_canonical_each`.
    pub fn objects_each_wave(
        &self,
        ids: &[ObjectId],
    ) -> ContentResult<Vec<ContentResult<Vec<u8>>>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let read = self
            .with(|cache| self.ports.objects_each_with(cache, ids))
            .map_err(|error| error.object_demand())?;
        if read.len() != ids.len() {
            return Err(ContentError::BatchCardinality {
                requested: ids.len(),
                returned: read.len(),
            });
        }
        let mut out = Vec::with_capacity(read.len());
        for item in read {
            match item {
                Ok(bytes) => out.push(Ok(bytes)),
                Err(error) => {
                    self.spoiled.set(true);
                    out.push(Err(error.object_demand()));
                }
            }
        }
        Ok(out)
    }

    /// Releases the held roots, then reads the `ids` not held, not failed,
    /// in one per-object demand and holds each one read while the held bytes
    /// stay within [`ROOT_BYTES`]; an object's own failure is recorded as
    /// every per-object read records it.
    pub fn hold_each(&self, ids: &[ObjectId]) -> ContentResult<()> {
        *self.held.borrow_mut() = (HashMap::new(), 0);
        let mut wanted: Vec<ObjectId> = Vec::new();
        for id in ids {
            if !wanted.contains(id) {
                wanted.push(*id);
            }
        }
        // Nothing is read ahead once the failure record could fill.
        if wanted.is_empty() || !self.room(wanted.len()) {
            return Ok(());
        }
        let each = self.read_canonical_each(&wanted)?;
        let mut held = self.held.borrow_mut();
        for (id, read) in wanted.into_iter().zip(each) {
            if let Ok(bytes) = read {
                if held.1.saturating_add(bytes.len()) <= ROOT_BYTES {
                    held.1 += bytes.len();
                    held.0.insert(id, bytes);
                }
            }
        }
        Ok(())
    }

    /// The held roots `ids` name, when every one is held.
    fn held(&self, ids: &[ObjectId]) -> Option<Vec<Vec<u8>>> {
        let held = self.held.borrow();
        if held.0.is_empty() {
            return None;
        }
        ids.iter().map(|id| held.0.get(id).cloned()).collect()
    }

    /// Whether the Store pays a round trip per demand (PostgreSQL), where
    /// `file.grep` and `file.glob` take wide windows (#818 R6).
    pub fn wide(&self) -> bool {
        self.ports.batched_reads()
    }

    /// The call's directory memo, for a window of versions (#818 H5).
    pub fn memo(&self) -> RefMut<'_, DirectoryMemo> {
        self.directories.borrow_mut()
    }

    /// Whether the failure record has room for `count` more objects, so a
    /// per-object read of that many can record every failure it meets.
    pub fn room(&self, count: usize) -> bool {
        self.failed.borrow().len().saturating_add(count) <= MEMO
    }

    /// The recorded failure of the first of `ids` a per-object read found
    /// failed, in request order.
    fn recorded(&self, ids: &[ObjectId]) -> Option<ContentError> {
        let failed = self.failed.borrow();
        if failed.is_empty() {
            return None;
        }
        ids.iter().find_map(|id| failed.get(id).cloned())
    }

    /// The entry at a checked absolute `path` of the saved tree `root`,
    /// looked up strictly (as [`super::snapshot::lookup`]) through the
    /// call's caches, each directory's names bound through the call's
    /// directory memo (#818 H3): a history call walks the same path in many
    /// versions, and their unchanged directories bind it once.
    pub fn entry(&self, root: ObjectId, path: &str) -> Result<Option<EntryFacts>, SdkRefusal> {
        let tree = TreeTable::open(self, FilesystemRootId(root)).map_err(args::content)?;
        self.lookup(&tree, path)
    }

    /// [`Self::entry`] in a tree already open.
    pub fn lookup(&self, tree: &TreeTable, path: &str) -> Result<Option<EntryFacts>, SdkRefusal> {
        super::root::lookup_bound(self, tree, path, &mut |serial, name| {
            self.bind(tree, serial, name)
        })
    }

    /// The serial `name` binds in directory `serial` of `tree`, through the
    /// memo; `None` when unbound or when `serial` is no directory.
    fn bind(&self, tree: &TreeTable, serial: u64, name: &PathName) -> ContentResult<Option<u64>> {
        let directory = match tree.value(self, serial)? {
            Some(value) if value.kind == InodeKind::Directory => DirectoryRoot(value.content_root),
            _ => return Ok(None),
        };
        if let Some(binding) = self.directories.borrow().get(directory, name) {
            return Ok(binding);
        }
        let binding = lookup(self, directory, name)?;
        self.directories
            .borrow_mut()
            .insert(directory, name.clone(), binding);
        Ok(binding)
    }

    /// Runs `demand` through the call's caches, made on first use.
    fn with<T>(
        &self,
        demand: impl FnOnce(&mut ReadCache) -> Result<T, Arc<PortError>>,
    ) -> Result<T, Arc<PortError>> {
        let mut slot = self.cache.borrow_mut();
        let cache = match &mut *slot {
            Some(cache) => cache,
            empty => empty.insert(
                ReadCache::over(self.ports.left())
                    .map_err(|error| Arc::new(PortError::Storage(error)))?,
            ),
        };
        demand(cache).inspect_err(|_| self.spoiled.set(true))
    }

    /// The regular files `ids` in the batches [`Self::open`] takes, in order:
    /// each one demand ([`wide_batches`]). A root's canonical size is bounded
    /// from its file length, read here: a whole-file root is its payload plus
    /// a fixed overhead, a chunked or empty file's root is its fixed-size
    /// state.
    pub fn batched(&self, ids: &[ObjectId]) -> Result<Vec<std::ops::Range<usize>>, SdkRefusal> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let lengths = self.lengths(ids)?;
        if lengths.len() != ids.len() {
            return Err(args::failed("file length cardinality"));
        }
        Ok(wide_batches(&lengths))
    }

    /// Regular files' lengths through the call's caches (#818 R4).
    /// Answered from the kept lengths when every file is kept (#818 H6),
    /// the first kept failure in request order refusing as the demand's
    /// failure would.
    pub fn lengths(&self, ids: &[ObjectId]) -> Result<Vec<u64>, SdkRefusal> {
        let kept: Option<Vec<_>> = {
            let lengths = self.lengths.borrow();
            ids.iter().map(|id| lengths.get(id).cloned()).collect()
        };
        match kept {
            Some(kept) if !ids.is_empty() => kept
                .into_iter()
                .map(|kept| kept.map_err(args::failed))
                .collect(),
            _ => self
                .with(|cache| self.ports.lengths_with(cache, ids))
                .map_err(args::failed),
        }
    }

    /// The regular files `ids` opened as views, in order, their roots read in
    /// one demand, so their delta chains are resolved level by level together
    /// instead of file by file.
    pub fn open(&self, ids: &[ObjectId]) -> Result<Vec<FileView>, SdkRefusal> {
        let canonical = crate::telemetry::timed("sdk.lines", |timing| {
            timing
                .child("content.read")
                .run(|_| self.read_canonical_batch(ids))
        })
        .map_err(args::content)?;
        if canonical.len() != ids.len() {
            return Err(args::failed("root cardinality"));
        }
        ids.iter()
            .zip(canonical)
            .map(|(id, canonical)| FileView::from_canonical(*id, canonical).map_err(args::content))
            .collect()
    }
}

impl Drop for Cached<'_> {
    fn drop(&mut self) {
        if let (Some(cache), false) = (self.cache.take(), self.spoiled.get()) {
            self.ports.leave(cache.into_kept());
        }
    }
}

/// Roots read in one demand, and their canonical bytes at most: an eighth
/// of the storage reader's per-demand limit, so a batch holds little.
pub const ROOTS: usize = 64;
pub const ROOT_BYTES: usize = 4 * 1024 * 1024;
/// Files `file.grep` gathers at most before it reads them, [`ROOT_BYTES`] a
/// demand, where a demand costs a round trip (PostgreSQL). It begins with
/// [`ROOTS`], all it takes elsewhere, then takes four times as many each
/// time: a page that is full early has read few files past its last line.
pub const GATHERED: usize = 1_024;
/// Folders a count's walk reads together (#1303), and files whose roots one
/// demand of a grep reads up to [`ROOT_BYTES`]; more files only within
/// [`WIDE_BYTES`].
pub const WIDE_ROOTS: usize = 256;
pub const WIDE_BYTES: usize = 1024 * 1024;

/// The most canonical bytes a regular file's root of `length` has.
pub fn root_bound(length: u64) -> usize {
    usize::try_from(length)
        .unwrap_or(usize::MAX)
        .saturating_add(WHOLE_FILE_CANONICAL_OVERHEAD)
        .max(FILE_STATE_CANONICAL_BYTES)
}

/// Consecutive runs of files, by their lengths, read one demand each: at
/// most [`ROOTS`] files and [`ROOT_BYTES`] of bounded root bytes, except a
/// single file over that bound, which goes alone.
pub fn batches(lengths: &[u64]) -> Vec<std::ops::Range<usize>> {
    runs(lengths, |files, bytes| files > ROOTS || bytes > ROOT_BYTES)
}

/// [`batches`] for a Store that is a round trip away: of any number of files,
/// at most [`ROOT_BYTES`] for the first [`WIDE_ROOTS`] of a run and
/// [`WIDE_BYTES`] with more.
pub fn wide_batches(lengths: &[u64]) -> Vec<std::ops::Range<usize>> {
    runs(lengths, |files, bytes| match files > WIDE_ROOTS {
        true => bytes > WIDE_BYTES,
        false => bytes > ROOT_BYTES,
    })
}

/// Consecutive runs of files, by their lengths, each ending before the file
/// with which its count and its root bytes would be `over`.
fn runs(lengths: &[u64], over: impl Fn(usize, usize) -> bool) -> Vec<std::ops::Range<usize>> {
    let (mut runs, mut from, mut bytes) = (Vec::new(), 0, 0usize);
    for (at, &length) in lengths.iter().enumerate() {
        let size = root_bound(length);
        if at > from && over(at - from + 1, bytes.saturating_add(size)) {
            runs.push(from..at);
            (from, bytes) = (at, 0);
        }
        bytes = bytes.saturating_add(size);
    }
    if from < lengths.len() {
        runs.push(from..lengths.len());
    }
    runs
}

impl AuthenticatedObjects for Cached<'_> {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        if let Some(error) = self.recorded(ids) {
            return Err(error);
        }
        if let Some(held) = self.held(ids) {
            return Ok(held);
        }
        self.with(|cache| self.ports.objects_with(cache, ids, usize::MAX))
            .map_err(|error| error.object_demand())
    }

    /// Each object's own result (#818 H5), through the call's caches: an
    /// object's own failure is recorded and returned for it; a failure of the
    /// demand itself (the session, the transport) fails the call. An object
    /// recorded failed is not read again.
    ///
    /// Each object is read once however often `ids` names it. A demand that
    /// could overfill the failure record ([`Cached::room`]) is not made: it
    /// fails as a whole with [`FULL`], which a caller reading ahead checks
    /// for first and never meets.
    fn read_canonical_each(&self, ids: &[ObjectId]) -> ContentResult<Vec<ContentResult<Vec<u8>>>> {
        let wanted: Vec<ObjectId> = {
            let failed = self.failed.borrow();
            let mut wanted: Vec<ObjectId> = Vec::new();
            let mut seen = std::collections::HashSet::new();
            for id in ids {
                if !failed.contains_key(id) && seen.insert(*id) {
                    wanted.push(*id);
                }
            }
            wanted
        };
        if !self.room(wanted.len()) {
            return Err(FULL);
        }
        let read = if wanted.is_empty() {
            Vec::new()
        } else {
            self.with(|cache| self.ports.objects_each_with(cache, &wanted))
                .map_err(|error| error.object_demand())?
        };
        if read.len() != wanted.len() {
            return Err(ContentError::BatchCardinality {
                requested: wanted.len(),
                returned: read.len(),
            });
        }
        let mut found: HashMap<ObjectId, Vec<u8>> = HashMap::with_capacity(wanted.len());
        {
            let mut failed = self.failed.borrow_mut();
            for (id, read) in wanted.into_iter().zip(read) {
                match read {
                    Ok(bytes) => {
                        found.insert(id, bytes);
                    }
                    Err(error) => {
                        failed.insert(id, error.object_demand());
                        self.spoiled.set(true);
                    }
                }
            }
        }
        Ok(ids
            .iter()
            .map(|id| match self.recorded(std::slice::from_ref(id)) {
                Some(error) => Err(error),
                None => found.get(id).cloned().ok_or(ContentError::MissingObject),
            })
            .collect())
    }

    fn reads_each_at_once(&self) -> bool {
        self.ports.reads_each_at_once()
    }

    /// Held roots' lengths from their bytes, the rest from one Store lookup. An
    /// object recorded failed is no answer: its read refuses as before.
    fn canonical_lengths(&self, ids: &[ObjectId]) -> ContentResult<Option<Vec<usize>>> {
        if self.recorded(ids).is_some() {
            return Ok(None);
        }
        let known = {
            let held = self.held.borrow();
            ids.iter().map(|id| held.0.get(id).map(Vec::len)).collect()
        };
        layerfs_content::object::lengths_known_or_asked(ids, known, |misses| {
            self.ports
                .canonical_lengths(misses)
                .map_err(|error| error.object_demand())
        })
    }

    fn read_canonical_batch_within(
        &self,
        ids: &[ObjectId],
        bytes: usize,
        _scope: layerfs_telemetry::timer::TimingScope<'_>,
    ) -> ContentResult<Vec<Vec<u8>>> {
        if let Some(error) = self.recorded(ids) {
            return Err(error);
        }
        if let Some(held) = self.held(ids) {
            let actual = held
                .iter()
                .fold(0_usize, |sum, value| sum.saturating_add(value.len()));
            if actual > bytes {
                return Err(ContentError::ObjectLimitExceeded {
                    limit: bytes,
                    actual,
                });
            }
            return Ok(held);
        }
        self.with(|cache| self.ports.objects_with(cache, ids, bytes))
            .map_err(|error| error.object_demand())
    }
}

/// Read-only `AuthenticatedObjects` view pairing a caller-owned bounded wave
/// map (such as `project.export`'s 4 MiB prefetch buffer) with a fallback reader.
/// Lives in `cache.rs` so the crate keeps one owner for object-reader adapters.
pub struct WaveReader<'a> {
    objects: &'a HashMap<ObjectId, Vec<u8>>,
    failed: &'a HashMap<ObjectId, ContentError>,
    fallback: &'a dyn AuthenticatedObjects,
}

impl<'a> WaveReader<'a> {
    pub fn new(
        objects: &'a HashMap<ObjectId, Vec<u8>>,
        failed: &'a HashMap<ObjectId, ContentError>,
        fallback: &'a dyn AuthenticatedObjects,
    ) -> Self {
        Self {
            objects,
            failed,
            fallback,
        }
    }
}

impl AuthenticatedObjects for WaveReader<'_> {
    fn decoded_pages(
        &self,
    ) -> Option<&layerfs_content::filesystem::tree::pages::decoded::DecodedPages> {
        self.fallback.decoded_pages()
    }

    fn reads_each_at_once(&self) -> bool {
        self.fallback.reads_each_at_once()
    }

    fn canonical_lengths(&self, ids: &[ObjectId]) -> ContentResult<Option<Vec<usize>>> {
        let mut known = Vec::with_capacity(ids.len());
        for id in ids {
            if self.failed.contains_key(id) {
                return Ok(None);
            }
            known.push(self.objects.get(id).map(Vec::len));
        }
        layerfs_content::object::lengths_known_or_asked(ids, known, |misses| {
            self.fallback.canonical_lengths(misses)
        })
    }

    fn read_canonical_each(&self, ids: &[ObjectId]) -> ContentResult<Vec<ContentResult<Vec<u8>>>> {
        let mut out: Vec<Option<ContentResult<Vec<u8>>>> = Vec::with_capacity(ids.len());
        let mut misses = Vec::new();
        let mut miss_slots = Vec::new();
        for (idx, id) in ids.iter().enumerate() {
            if let Some(err) = self.failed.get(id) {
                out.push(Some(Err(err.clone())));
            } else if let Some(body) = self.objects.get(id) {
                out.push(Some(Ok(body.clone())));
            } else {
                out.push(None);
                misses.push(*id);
                miss_slots.push(idx);
            }
        }
        if !misses.is_empty() {
            let fetched = self.fallback.read_canonical_each(&misses)?;
            if fetched.len() != misses.len() {
                return Err(ContentError::BatchCardinality {
                    requested: misses.len(),
                    returned: fetched.len(),
                });
            }
            for (slot, result) in miss_slots.into_iter().zip(fetched) {
                out[slot] = Some(result);
            }
        }
        out.into_iter()
            .map(|entry| entry.ok_or(ContentError::MissingObject))
            .collect()
    }

    fn read_canonical_batch_within(
        &self,
        ids: &[ObjectId],
        bytes: usize,
        scope: layerfs_telemetry::timer::TimingScope<'_>,
    ) -> ContentResult<Vec<Vec<u8>>> {
        let mut out: Vec<Option<Vec<u8>>> = Vec::with_capacity(ids.len());
        let mut misses = Vec::new();
        let mut miss_slots = Vec::new();
        let mut hit_bytes = 0_usize;
        for (idx, id) in ids.iter().enumerate() {
            if let Some(err) = self.failed.get(id) {
                return Err(err.clone());
            }
            if let Some(body) = self.objects.get(id) {
                hit_bytes = hit_bytes
                    .checked_add(body.len())
                    .ok_or(ContentError::LengthOverflow)?;
                if hit_bytes > bytes {
                    return Err(ContentError::ObjectLimitExceeded {
                        limit: bytes,
                        actual: hit_bytes,
                    });
                }
                out.push(Some(body.clone()));
            } else {
                out.push(None);
                misses.push(*id);
                miss_slots.push(idx);
            }
        }
        if !misses.is_empty() {
            let fetched = self.fallback.read_canonical_batch_within(
                &misses,
                bytes.saturating_sub(hit_bytes),
                scope,
            )?;
            if fetched.len() != misses.len() {
                return Err(ContentError::BatchCardinality {
                    requested: misses.len(),
                    returned: fetched.len(),
                });
            }
            for (slot, body) in miss_slots.into_iter().zip(fetched) {
                out[slot] = Some(body);
            }
        }
        out.into_iter()
            .map(|entry| entry.ok_or(ContentError::MissingObject))
            .collect()
    }

    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        let mut out: Vec<Option<Vec<u8>>> = Vec::with_capacity(ids.len());
        let mut misses = Vec::new();
        let mut miss_slots = Vec::new();
        for (idx, id) in ids.iter().enumerate() {
            if let Some(err) = self.failed.get(id) {
                return Err(err.clone());
            }
            if let Some(body) = self.objects.get(id) {
                out.push(Some(body.clone()));
            } else {
                out.push(None);
                misses.push(*id);
                miss_slots.push(idx);
            }
        }
        if !misses.is_empty() {
            let fetched = self.fallback.read_canonical_batch(&misses)?;
            if fetched.len() != misses.len() {
                return Err(ContentError::BatchCardinality {
                    requested: misses.len(),
                    returned: fetched.len(),
                });
            }
            for (slot, body) in miss_slots.into_iter().zip(fetched) {
                out[slot] = Some(body);
            }
        }
        out.into_iter()
            .map(|entry| entry.ok_or(ContentError::MissingObject))
            .collect()
    }
}
