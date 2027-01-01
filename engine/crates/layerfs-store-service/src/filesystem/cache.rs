//! One call's storage read caches over its Store ports (#352 F-035): the
//! pack bodies, decoded groups and decode arena a demand leaves behind serve
//! the call's next demands, instead of each demand starting cold. The caches
//! keep the storage reader's byte bounds; the control reader hands them from
//! one call to the next, and a call that met a failure leaves none.
use crate::lookup as args;
use crate::store::{PortError, StorePorts};
use layerfs_content::{
    compare::DirectoryMemo,
    encode_whole_file_payload,
    file::{mapping::FILE_STATE_CANONICAL_BYTES, FileView},
    filesystem::tree::entries::{EntryFacts, TreeTable},
    filesystem::{
        name::path::PathName,
        tree::{directory::read::lookup, pages::DirectoryRoot},
        FilesystemRootId,
    },
    object::{inode_leaf::InodeKind, IdentityMap},
    policy::WHOLE_FILE_CANONICAL_OVERHEAD,
    AuthenticatedObjects, ContentError, ContentResult, ObjectId, ObjectRole,
};
use layerfs_protocol::sdk::SdkRefusal;
use layerfs_storage::{
    read::{Place, Scan, WINDOW_BYTES},
    ReadCache, StorageError,
};
use std::{
    cell::{Cell, RefCell, RefMut},
    sync::Arc,
};

/// Objects located under one hold of the Store's reader.
const PLACED: usize = 256;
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
    failed: RefCell<IdentityMap<ContentError>>,
    lengths: RefCell<IdentityMap<Result<u64, Arc<PortError>>>>,
    held: RefCell<(IdentityMap<Vec<u8>>, usize)>,
    /// The buffers of the call's ordered passes, made at its first
    /// ([`Self::scan`]).
    scan: RefCell<Option<Scan>>,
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
            failed: RefCell::new(IdentityMap::default()),
            lengths: RefCell::new(IdentityMap::default()),
            held: RefCell::new((IdentityMap::default(), 0)),
            scan: RefCell::new(None),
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

    /// Consecutive runs of `ids`, each what one [`Self::hold_each`] reads
    /// and holds: as [`wide_batches`] bounds them, by the lengths one lookup
    /// answers. None where a demand takes no round trip ([`Self::wide`]), for
    /// a lone object, and when one of them has no length, a missing object:
    /// each is then read where it is needed.
    pub fn runs(&self, ids: &[ObjectId]) -> ContentResult<Vec<std::ops::Range<usize>>> {
        if ids.len() < 2 || !self.wide() {
            return Ok(Vec::new());
        }
        let sizes = self.canonical_lengths(ids)?.unwrap_or_default();
        Ok(runs(sizes.into_iter(), over_wide))
    }

    /// Releases the held roots, then reads the `ids` not held, not failed,
    /// in one per-object demand and holds each one read while the held bytes
    /// stay within [`ROOT_BYTES`]; an object's own failure is recorded as
    /// every per-object read records it.
    pub fn hold_each(&self, ids: &[ObjectId]) -> ContentResult<()> {
        *self.held.borrow_mut() = (IdentityMap::default(), 0);
        let mut seen = IdentityMap::with_capacity_and_hasher(ids.len(), Default::default());
        let mut wanted = ids.to_vec();
        wanted.retain(|id| seen.insert(*id, ()).is_none());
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
        match self.canonical_lengths(ids).map_err(args::content)? {
            Some(lengths) => {
                if lengths.len() != ids.len() {
                    return Err(args::failed("file length cardinality"));
                }
                Ok(runs(lengths.into_iter(), over_wide))
            }
            None => Ok((0..ids.len()).map(|i| i..i + 1).collect()),
        }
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

    /// Where the regular files `ids` lie; `None` where the Store has no range
    /// reads.
    pub fn places(&self, ids: &[ObjectId]) -> Result<Option<Placed>, SdkRefusal> {
        let mut sorted = ids.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        self.places_sorted_unique(&sorted)
    }

    /// [`Self::places`] for callers whose slice is already sorted and unique.
    pub fn places_sorted_unique(&self, sorted: &[ObjectId]) -> Result<Option<Placed>, SdkRefusal> {
        let mut placed = Placed::default();
        let width = if self.wide() {
            layerfs_storage::policy::READ_OBJECT_LIMIT
        } else {
            PLACED
        };
        for page in sorted.chunks(width) {
            let Some(places) = self.ports.places(page).map_err(args::failed)? else {
                return Ok(None);
            };
            for (id, place) in page.iter().zip(places) {
                match place {
                    Some(place)
                        if place.role == ObjectRole::WholeFile
                            && place.payload_length().is_ok() =>
                    {
                        placed.whole.push((*id, place));
                    }
                    Some(_) => placed.other.push(*id),
                    None => placed.missing.push(*id),
                }
            }
        }
        placed
            .whole
            .sort_unstable_by_key(|(_, place)| (place.pack, place.group, place.record));
        Ok(Some(placed))
    }

    /// Shows the whole files at `rows`, in the order [`Self::places`] gives
    /// them, each once it is rebuilt, or why it is not, and keeps none; those no
    /// longer `wanted` are left out.
    pub fn scan(
        &self,
        rows: &[(ObjectId, Place)],
        wanted: &dyn Fn(&ObjectId) -> bool,
        show: &mut dyn FnMut(ObjectId, Result<FileView, SdkRefusal>),
    ) -> Result<(), SdkRefusal> {
        self.scan_bytes(rows, wanted, &mut |id, payload| {
            let view = payload.and_then(|payload| {
                encode_whole_file_payload(payload)
                    .and_then(|canonical| FileView::from_canonical(id, canonical))
                    .map_err(args::content)
            });
            show(id, view);
        })
    }

    /// Shows raw authenticated whole-file payload bytes borrowed from `Scan::room`,
    /// letting callers filter before allocating canonical framing or `FileView`.
    #[allow(clippy::type_complexity)]
    pub fn scan_bytes(
        &self,
        rows: &[(ObjectId, Place)],
        wanted: &dyn Fn(&ObjectId) -> bool,
        show: &mut dyn FnMut(ObjectId, Result<&[u8], SdkRefusal>),
    ) -> Result<(), SdkRefusal> {
        // What is missing is named, as where its record is.
        let refused = |error| match PortError::Storage(error) {
            missing @ PortError::Storage(StorageError::ObjectMissing(_)) => args::failed(missing),
            error => args::content(error.object_demand()),
        };
        let mut slot = self.scan.borrow_mut();
        let window = match &mut *slot {
            Some(window) => window,
            empty => empty.insert(
                Scan::new().map_err(|error| args::failed(Arc::new(PortError::Storage(error))))?,
            ),
        };
        let mut rest = rows;
        loop {
            let (mut ids, mut places, mut ends, mut bytes) = (vec![], vec![], vec![], 0);
            for (at, (id, place)) in rest.iter().enumerate() {
                if !wanted(id) {
                    continue;
                }
                bytes += place.canonical as usize;
                if bytes > WINDOW_BYTES && !ids.is_empty() {
                    break;
                }
                ids.push(*id);
                places.push(Some(*place));
                ends.push(at + 1);
            }
            if ids.is_empty() {
                return Ok(());
            }
            let mut take = |at: usize, payload: layerfs_storage::StorageResult<&[u8]>| {
                let id = ids[at];
                if wanted(&id) {
                    show(id, payload.map_err(refused));
                }
            };
            let took = match self.ports.window(window, &ids, &places, &mut take) {
                Ok(took) => took,
                // The window's failure is that of each of its files.
                Err(error) if error.object_owned() => {
                    for id in &ids {
                        show(*id, Err(args::content(error.object_demand())));
                    }
                    ids.len()
                }
                Err(error) => return Err(args::failed(error)),
            };
            rest = &rest[ends[took - 1]..];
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

/// Where regular files lie ([`Cached::places`]).
#[derive(Default)]
pub struct Placed {
    /// The whole files, in the order their packs hold them.
    pub whole: Vec<(ObjectId, Place)>,
    /// What a window does not read: the roots of chunked files, and empty files.
    pub other: Vec<ObjectId>,
    /// What is not stored.
    pub missing: Vec<ObjectId>,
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
/// [`ROOTS`], then takes four times as many each time: a page that is full
/// early has read few files past its last line. Elsewhere it reads them in
/// stored order, [`MEMO`] at most (`text::sift`).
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
    let sizes = lengths.iter().map(|length| root_bound(*length));
    runs(sizes, |files, bytes| files > ROOTS || bytes > ROOT_BYTES)
}

/// [`batches`] for a Store that is a round trip away: of any number of files,
/// at most [`ROOT_BYTES`] for the first [`WIDE_ROOTS`] of a run and
/// [`WIDE_BYTES`] with more.
pub fn wide_batches(lengths: &[u64]) -> Vec<std::ops::Range<usize>> {
    runs(lengths.iter().map(|length| root_bound(*length)), over_wide)
}

fn over_wide(files: usize, bytes: usize) -> bool {
    match files > WIDE_ROOTS {
        true => bytes > WIDE_BYTES,
        false => bytes > ROOT_BYTES,
    }
}

/// Consecutive runs of roots, by their bytes, each ending before the root
/// with which its count and its bytes would be `over`.
fn runs(
    sizes: impl ExactSizeIterator<Item = usize>,
    over: fn(usize, usize) -> bool,
) -> Vec<std::ops::Range<usize>> {
    let (mut runs, mut from, mut bytes, count) = (Vec::new(), 0, 0usize, sizes.len());
    for (at, size) in sizes.enumerate() {
        if at > from && over(at - from + 1, bytes.saturating_add(size)) {
            runs.push(from..at);
            (from, bytes) = (at, 0);
        }
        bytes = bytes.saturating_add(size);
    }
    if from < count {
        runs.push(from..count);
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
            let mut seen = IdentityMap::with_capacity_and_hasher(ids.len(), Default::default());
            for id in ids {
                if !failed.contains_key(id) && seen.insert(*id, ()).is_none() {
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
        let mut found: IdentityMap<Vec<u8>> =
            IdentityMap::with_capacity_and_hasher(wanted.len(), Default::default());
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

    fn decoded_pages(
        &self,
    ) -> Option<&layerfs_content::filesystem::tree::pages::decoded::DecodedPages> {
        Some(self.ports.decoded_pages())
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
