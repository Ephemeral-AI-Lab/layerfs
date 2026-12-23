//! Bounded immutable-object cache. Eviction never changes authoritative state.
//!
//! An entry holds the one body every reader of that object shares (#393): a
//! hit lends the body and copies nothing. Eviction drops the cache's own
//! reference and its charge; a reader that still holds the body keeps those
//! bytes alive outside the charge, for as long as it holds them.
use layerfs_content::filesystem::tree::attribute::PortableMetadata;
use layerfs_content::object::inode_leaf::InodeKind;
use layerfs_content::policy::WHOLE_FILE_CANONICAL_OVERHEAD;
use layerfs_content::{
    ContentError, ContentResult, FinalizedObject, ObjectId, ObjectRole, VerifiedObject,
};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    ops::Range,
    sync::{Arc, Condvar, Mutex, Weak},
    thread::{self, JoinHandle},
};

pub(crate) struct PrefetchJob {
    pub(crate) source: Arc<dyn layerfs_content::AuthenticatedObjects + Send + Sync>,
    pub(crate) cache: Weak<CanonicalCache>,
    pub(crate) stream: crate::base::streams::StreamId,
    pub(crate) state: layerfs_content::file::mapping::FileState,
    pub(crate) range: Range<u64>,
}

struct PrefetchQueue {
    pending: Option<PrefetchJob>,
    active: Option<(ObjectId, Range<u64>)>,
    sync_active: Vec<(u64, thread::ThreadId, ObjectId, Range<u64>)>,
    next_sync_id: u64,
    closed: bool,
    worker_exited: bool,
}

pub(crate) struct SyncGuard {
    queue: Arc<(Mutex<PrefetchQueue>, Condvar, Condvar)>,
    id: u64,
}
impl Drop for SyncGuard {
    fn drop(&mut self) {
        let (lock, _, done) = &*self.queue;
        {
            let mut q = lock.lock().unwrap_or_else(|poison| poison.into_inner());
            q.sync_active.retain(|(id, _, _, _)| *id != self.id);
        }
        done.notify_all();
    }
}

pub(crate) struct Prefetcher {
    queue: Arc<(Mutex<PrefetchQueue>, Condvar, Condvar)>,
    thread: Mutex<Option<JoinHandle<()>>>,
}
impl Prefetcher {
    fn new() -> Self {
        Self {
            queue: Arc::new((
                Mutex::new(PrefetchQueue {
                    pending: None,
                    active: None,
                    sync_active: Vec::new(),
                    next_sync_id: 0,
                    closed: false,
                    worker_exited: false,
                }),
                Condvar::new(),
                Condvar::new(),
            )),
            thread: Mutex::new(None),
        }
    }
    pub(crate) fn register_sync(&self, root: ObjectId, range: Range<u64>) -> SyncGuard {
        let (lock, _, _) = &*self.queue;
        let mut q = lock.lock().unwrap_or_else(|poison| poison.into_inner());
        q.next_sync_id = q.next_sync_id.wrapping_add(1);
        let id = q.next_sync_id;
        q.sync_active
            .push((id, thread::current().id(), root, range));
        SyncGuard {
            queue: self.queue.clone(),
            id,
        }
    }
    pub(crate) fn try_schedule(&self, job: PrefetchJob) -> bool {
        let (lock, wake, _) = &*self.queue;
        {
            let q = lock.lock().unwrap_or_else(|poison| poison.into_inner());
            if q.closed || q.worker_exited || q.pending.is_some() || q.active.is_some() {
                return false;
            }
        }
        {
            let mut slot = self
                .thread
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if slot.as_ref().is_some_and(JoinHandle::is_finished) {
                if let Some(handle) = slot.take() {
                    drop(handle.join());
                }
                retire_worker(&self.queue);
                return false;
            }
            if slot.is_none() {
                let queue = self.queue.clone();
                match thread::Builder::new()
                    .name("layerfs-vfs-prefetch".into())
                    .spawn(move || prefetch_loop(queue))
                {
                    Ok(handle) => *slot = Some(handle),
                    Err(_) => return false,
                }
            }
        }
        let mut q = lock.lock().unwrap_or_else(|poison| poison.into_inner());
        if q.closed || q.worker_exited || q.pending.is_some() || q.active.is_some() {
            return false;
        }
        q.pending = Some(job);
        drop(q);
        wake.notify_one();
        true
    }
    pub(crate) fn wait_if_covering(&self, root: ObjectId, start: u64, end: u64) {
        let me = thread::current().id();
        let (lock, _, done) = &*self.queue;
        let mut q = lock.lock().unwrap_or_else(|poison| poison.into_inner());
        while !q.closed {
            let covers_active = q
                .active
                .as_ref()
                .is_some_and(|(r, range)| *r == root && range.start < end && start < range.end);
            let covers_pending = q.pending.as_ref().is_some_and(|job| {
                job.stream.root == root && job.range.start < end && start < job.range.end
            });
            let covers_sync = q.sync_active.iter().any(|(_, tid, r, range)| {
                *tid != me && *r == root && range.start < end && start < range.end
            });
            if !covers_active && !covers_pending && !covers_sync {
                break;
            }
            q = done.wait(q).unwrap_or_else(|poison| poison.into_inner());
        }
    }
}
impl Drop for Prefetcher {
    fn drop(&mut self) {
        let (lock, wake, done) = &*self.queue;
        {
            let mut q = lock.lock().unwrap_or_else(|poison| poison.into_inner());
            q.closed = true;
            q.pending = None;
        }
        wake.notify_all();
        done.notify_all();
        let handle = self
            .thread
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        if let Some(handle) = handle {
            if handle.thread().id() != thread::current().id() {
                drop(handle.join());
            }
        }
    }
}

fn retire_worker(queue: &(Mutex<PrefetchQueue>, Condvar, Condvar)) {
    let (lock, _, done) = queue;
    let dropped = {
        let mut q = lock.lock().unwrap_or_else(|poison| poison.into_inner());
        q.worker_exited = true;
        q.active = None;
        q.pending.take()
    };
    done.notify_all();
    drop(dropped);
}

fn prefetch_loop(queue: Arc<(Mutex<PrefetchQueue>, Condvar, Condvar)>) {
    // Once the single worker exits (including panic unwind), reject further
    // async jobs and wake all waiters so foreground reads fall back to sync/demand.
    struct WorkerGuard<'a>(&'a (Mutex<PrefetchQueue>, Condvar, Condvar));
    impl Drop for WorkerGuard<'_> {
        fn drop(&mut self) {
            retire_worker(self.0);
        }
    }
    struct ActiveGuard<'a>(&'a (Mutex<PrefetchQueue>, Condvar, Condvar));
    impl Drop for ActiveGuard<'_> {
        fn drop(&mut self) {
            if thread::panicking() {
                retire_worker(self.0);
                return;
            }
            let (lock, _, done) = self.0;
            {
                let mut q = lock.lock().unwrap_or_else(|poison| poison.into_inner());
                q.active = None;
            }
            done.notify_all();
        }
    }
    let _worker = WorkerGuard(&queue);
    let (lock, wake, _) = &*queue;
    loop {
        let job = {
            let mut q = lock.lock().unwrap_or_else(|poison| poison.into_inner());
            loop {
                if q.closed {
                    return;
                }
                if let Some(job) = q.pending.take() {
                    q.active = Some((job.stream.root, job.range.clone()));
                    break job;
                }
                q = wake.wait(q).unwrap_or_else(|poison| poison.into_inner());
            }
        };
        let _active = ActiveGuard(&queue);
        if let Some(cache) = job.cache.upgrade() {
            let planned = job.range.end;
            let client = crate::CanonicalClient::with_cache(job.source, None, cache.clone());
            match client.read_ahead(job.state, job.range.clone()) {
                Ok(stop) => {
                    if let Ok(mut state) = cache.state.lock() {
                        state.streams.stopped(job.stream, planned, 0, stop);
                    }
                }
                Err(_) => {
                    if let Ok(mut state) = cache.state.lock() {
                        state.streams.failed(job.stream, planned, job.range.start);
                    }
                }
            }
        }
    }
}

pub(crate) struct State {
    pub(crate) cache: Cache,
    /// Derived child-directory counts of base directories, by content root.
    pub(crate) counts: crate::base::link_counts::DirectoryCounts,
    pub(crate) work: crate::ClientWork,
    /// Sequential read streams its clients follow, for read-ahead.
    pub(crate) streams: crate::base::streams::Streams,
}

/// One bounded immutable cache allowance shared by operation-scoped providers.
///
/// This owner contains authenticated bytes and cumulative observations, not
/// authority or provider errors. Its caller must restrict every sharing client
/// to one declared authorization context; an object ID does not grant access.
pub struct CanonicalCache {
    pub(crate) state: Mutex<State>,
    /// Decoded pages of objects this cache's clients authenticated, within
    /// their own fixed budget (#364).
    pub(crate) decoded: layerfs_content::filesystem::tree::pages::decoded::DecodedPages,
    /// Inode values walks of an inode table checked, by table and serial,
    /// within their own fixed share of this allowance (#287).
    pub(crate) inodes: crate::base::inode_memo::InodeMemo,
    /// Bounded single-slot background prefetcher for double-buffered sequential reads.
    pub(crate) prefetcher: Prefetcher,
}
impl CanonicalCache {
    /// Selects one allowance, shared across all clients retaining this owner.
    /// Oversized objects bypass retention instead of refusing valid demand.
    /// Decoded pages get their own budget, never more than this allowance.
    pub fn new(bytes: usize) -> Self {
        let decoded =
            layerfs_content::filesystem::tree::pages::decoded::DECODED_PAGE_BYTES.min(bytes);
        Self::with_decoded(bytes, decoded)
    }
    /// [`Self::new`] with an explicit decoded-page budget; zero keeps none.
    pub fn with_decoded(bytes: usize, decoded: usize) -> Self {
        Self {
            state: Mutex::new(State {
                cache: Cache::new(bytes),
                counts: Default::default(),
                streams: Default::default(),
                work: crate::ClientWork::default(),
            }),
            decoded: layerfs_content::filesystem::tree::pages::decoded::DecodedPages::new(decoded),
            inodes: crate::base::inode_memo::InodeMemo::new(bytes),
            prefetcher: Prefetcher::new(),
        }
    }
    /// Cumulative shared-owner counters and current logical cache charge.
    /// Charges and counters are not a measured allocation or residency bound.
    pub fn diagnostics(&self) -> ContentResult<crate::ClientWork> {
        let state = self
            .state
            .lock()
            .map_err(|_| ContentError::ProviderFailure {
                what: "base cache owner",
            })?;
        let mut work = state.work;
        work.charged_cache_bytes = state.cache.charged();
        work.cached_objects = state.cache.entries();
        work.speculative_unused_evictions = state.cache.speculative_unused_evictions;
        work.directory_counts = state.counts.len();
        work.file_lengths = state.cache.lengths();
        work.portable_metadata = state.cache.portables();
        work.decoded = self.decoded.work();
        Ok(work)
    }
    /// Places what one Commit constructed in this cache, once that Commit's
    /// root is known published. Each entry is charged and evicted like any
    /// other and moved in without a copy or a second hash: its identity is
    /// the one its `FinalizedObject` computed from these bytes. An object
    /// already cached is left as it is. A seeded entry grants no authority.
    pub fn admit_constructed(&self, constructed: ConstructedObjects) -> ContentResult<()> {
        let ConstructedObjects {
            mut objects, order, ..
        } = constructed;
        let mut state = self
            .state
            .lock()
            .map_err(|_| ContentError::ProviderFailure {
                what: "base cache owner",
            })?;
        // Emission order: the root and the pages above the changed leaves
        // are placed last and are evicted last.
        for id in order {
            let evictions = match objects.remove(&id) {
                Some(Constructed::Object(value)) => {
                    let length = value.len() as u64;
                    let placed = state.cache.place(id, value.len(), || Arc::new(value));
                    if placed.is_some() {
                        state.work.seeded_objects = state.work.seeded_objects.saturating_add(1);
                        state.work.seeded_bytes = state.work.seeded_bytes.saturating_add(length);
                    }
                    placed
                }
                Some(Constructed::Length(length)) => {
                    let placed = state.cache.remember_length(id, length);
                    if placed.is_some() {
                        state.work.seeded_lengths = state.work.seeded_lengths.saturating_add(1);
                    }
                    placed
                }
                None => None,
            };
            state.work.evictions = state.work.evictions.saturating_add(evictions.unwrap_or(0));
        }
        Ok(())
    }
    /// An empty staging set bounded by a fixed share of this allowance.
    pub fn constructed(&self) -> ContentResult<ConstructedObjects> {
        let state = self
            .state
            .lock()
            .map_err(|_| ContentError::ProviderFailure {
                what: "base cache owner",
            })?;
        Ok(ConstructedObjects {
            objects: BTreeMap::new(),
            order: VecDeque::new(),
            charged: 0,
            limit: state.cache.capacity / CONSTRUCTED_SHARE,
            dropped: false,
        })
    }
}

/// One Commit may place at most this share of the allowance: a large Commit
/// never displaces the whole cache, and its staging set is bounded.
const CONSTRUCTED_SHARE: usize = 8;
/// What an object is charged beyond its bytes.
const OBJECT_CHARGE: usize = 256;
/// A chunk no longer than its own entry's bookkeeping charge is staged: an
/// attribute value's payload is such a chunk and cannot be told apart by role.
const CONSTRUCTED_CHUNK_BYTES: usize = OBJECT_CHARGE;

/// What is staged under one identity.
enum Constructed {
    /// The canonical bytes of a namespace object.
    Object(Vec<u8>),
    /// The logical length of a whole file, under its content root.
    Length(u64),
}
impl Constructed {
    fn charge(&self) -> usize {
        match self {
            Self::Object(value) => value.len() + OBJECT_CHARGE,
            Self::Length(_) => LENGTH_CHARGE,
        }
    }
}

/// Namespace objects one Commit constructed, held apart from every reader
/// until that Commit's root is published. Dropping it leaves no trace.
///
/// It keeps the objects that describe the tree (every role except a file's
/// payload) and the latest of them within its bound: construction emits
/// children before parents, so what remains of an oversized Commit is the
/// root and the pages nearest to it. Of a whole file it keeps the length
/// and not the payload.
pub struct ConstructedObjects {
    objects: BTreeMap<ObjectId, Constructed>,
    order: VecDeque<ObjectId>,
    charged: usize,
    limit: usize,
    /// Whether an object it would keep was dropped or evicted.
    dropped: bool,
}
impl ConstructedObjects {
    /// Copies one constructed object's bytes if it is kept. The identity is
    /// the finalized object's own, computed once from the same allocation.
    /// A whole file's length is its canonical length less the format's fixed
    /// overhead: the Store's own answer for that role.
    pub fn offer(&mut self, object: &FinalizedObject) {
        let bytes = object.canonical();
        let length = match object.role() {
            ObjectRole::WholeFile => match bytes.len().checked_sub(WHOLE_FILE_CANONICAL_OVERHEAD) {
                Some(length) if length > 0 => Some(length as u64),
                _ => return,
            },
            ObjectRole::Chunk if bytes.len() > CONSTRUCTED_CHUNK_BYTES => return,
            _ => None,
        };
        let charge = match length {
            Some(_) => LENGTH_CHARGE,
            None => bytes.len().saturating_add(OBJECT_CHARGE),
        };
        if self.objects.contains_key(&object.id()) {
            return;
        }
        if charge > self.limit {
            self.dropped = true;
            return;
        }
        while self.charged > self.limit - charge {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(dropped) = self.objects.remove(&oldest) {
                self.charged -= dropped.charge();
                self.dropped = true;
            }
        }
        self.charged += charge;
        let staged = match length {
            Some(length) => Constructed::Length(length),
            None => Constructed::Object(bytes.to_vec()),
        };
        self.objects.insert(object.id(), staged);
        self.order.push_back(object.id());
    }
    /// The canonical bytes staged under `id`, if this set kept them: a
    /// Commit's validation reads its own root here before the Store. Their
    /// identity is the one construction computed; a reader checks it again.
    pub fn object(&self, id: ObjectId) -> Option<&[u8]> {
        match self.objects.get(&id)? {
            Constructed::Object(value) => Some(value),
            Constructed::Length(_) => None,
        }
    }
    /// Whether this set holds `root` and every object it was offered and
    /// would keep: a validation of `root` then reads none of this Commit's
    /// own objects from the Store (#768 stage 2).
    pub fn covers(&self, root: ObjectId) -> bool {
        !self.dropped && self.object(root).is_some()
    }
    /// Objects and lengths currently staged.
    pub fn len(&self) -> usize {
        self.objects.len()
    }
    /// Whether nothing is staged.
    pub fn is_empty(&self) -> bool {
        self.objects.is_empty()
    }
}

/// What one remembered file length is charged against the allowance: its
/// value and the same bookkeeping allowance as an object.
const LENGTH_CHARGE: usize = 8 + 256;

/// What one remembered mode and mtime is charged: its sixteen bytes of
/// value and the same bookkeeping allowance as an object.
const PORTABLE_CHARGE: usize = 16 + 256;
/// What an age names: an object, a length, or the portable metadata of an
/// inode of one kind.
const OBJECT: u8 = 0;
const LENGTH: u8 = 1;
const fn portable_tag(kind: InodeKind) -> u8 {
    match kind {
        InodeKind::RegularFile => 2,
        InodeKind::Directory => 3,
        InodeKind::Symlink => 4,
    }
}

/// Most normal-segment object ids remembered after eviction for
/// `metadata_redemands` (~128 KiB, charged to the cache allowance when the
/// allowance is at least `SIBLING_PREFETCH_MIN_CACHE`).
const EVICTED_GHOST_LIMIT: usize = 4_096;
const EVICTED_GHOST_CHARGE: usize = 32;
/// Maximum share of the cache allowance speculative sibling prefetches may
/// occupy (`capacity / 4`: 16 MiB on a 64 MiB daemon, 4 MiB on a 16 MiB
/// Store-service cache).
const PROBATION_DIVISOR: usize = 4;

pub(crate) struct Cache {
    objects: BTreeMap<ObjectId, (Arc<Vec<u8>>, u64)>,
    /// Speculative small-file sibling prefetches: `(bytes, fifo_seq, used)`.
    /// Bounded strictly to `probation_limit` (`capacity / 4`) and evicted in
    /// insertion FIFO order; 1st demand hit marks `used = true` in place,
    /// 2nd demand hit promotes into normal LRU (`objects`).
    probation: BTreeMap<ObjectId, (Arc<Vec<u8>>, u64, bool)>,
    probation_order: BTreeMap<u64, ObjectId>,
    probation_charged: usize,
    probation_limit: usize,
    speculative_unused_evictions: u64,
    /// Logical lengths of regular files by content root: the Store's own
    /// answer, a pure function of that immutable root. They are charged to
    /// the same allowance and evicted in the same order as the objects.
    lengths: BTreeMap<ObjectId, (u64, u64)>,
    /// Checked portable mode and mtime by metadata root and inode kind: a
    /// pure function of that immutable root, decoded once from objects this
    /// cache's client authenticated. Charged and evicted like a length.
    portable: BTreeMap<(ObjectId, u8), (PortableMetadata, u64)>,
    /// Age, what the entry is, and its identity.
    ages: BTreeMap<(u64, u8, ObjectId), ()>,
    /// Bounded FIFO of recently evicted canonical metadata object ids.
    evicted_normal: BTreeSet<ObjectId>,
    evicted_normal_order: VecDeque<ObjectId>,
    evicted_ghost_limit: usize,
    /// Bytes charged to sibling groups, bindings, indexes and names (at most
    /// `capacity / 16`).
    sibling_bytes: usize,
    capacity: usize,
    charged: usize,
    epoch: u64,
}
impl Cache {
    pub(crate) fn new(capacity: usize) -> Self {
        let evicted_ghost_limit = if capacity >= crate::base::streams::SIBLING_PREFETCH_MIN_CACHE {
            EVICTED_GHOST_LIMIT
        } else {
            0
        };
        Self {
            objects: BTreeMap::new(),
            probation: BTreeMap::new(),
            probation_order: BTreeMap::new(),
            probation_charged: 0,
            probation_limit: capacity / PROBATION_DIVISOR,
            speculative_unused_evictions: 0,
            lengths: BTreeMap::new(),
            portable: BTreeMap::new(),
            ages: BTreeMap::new(),
            evicted_normal: BTreeSet::new(),
            evicted_normal_order: VecDeque::new(),
            evicted_ghost_limit,
            sibling_bytes: 0,
            capacity,
            charged: 0,
            epoch: 0,
        }
    }
    pub(crate) fn probation_limit(&self) -> usize {
        self.probation_limit
    }
    fn evict_one_probation(&mut self) -> Option<()> {
        let (_, id) = self.probation_order.pop_first()?;
        let (bytes, _, used) = self.probation.remove(&id)?;
        let freed = bytes.len() + OBJECT_CHARGE;
        self.probation_charged = self.probation_charged.saturating_sub(freed);
        self.charged = self.charged.saturating_sub(freed);
        if !used {
            self.speculative_unused_evictions = self.speculative_unused_evictions.saturating_add(1);
        }
        Some(())
    }
    /// Updates the byte charge held for directory-keyed sibling groups so
    /// `self.charged <= self.capacity` always holds.
    pub(crate) fn set_sibling_bytes(&mut self, bytes: usize) -> u64 {
        let target = bytes.min(self.capacity);
        if target <= self.sibling_bytes {
            self.charged = self.charged.saturating_sub(self.sibling_bytes - target);
            self.sibling_bytes = target;
            return 0;
        }
        let delta = target - self.sibling_bytes;
        let evicted = self.make_room(delta);
        self.charged = self.charged.saturating_add(delta);
        self.sibling_bytes = target;
        evicted
    }
    fn note_evicted_normal(&mut self, id: ObjectId) {
        if self.evicted_ghost_limit == 0 || !self.evicted_normal.insert(id) {
            return;
        }
        self.evicted_normal_order.push_back(id);
        self.charged = self.charged.saturating_add(EVICTED_GHOST_CHARGE);
        while self.evicted_normal_order.len() > self.evicted_ghost_limit {
            if let Some(oldest) = self.evicted_normal_order.pop_front() {
                if self.evicted_normal.remove(&oldest) {
                    self.charged = self.charged.saturating_sub(EVICTED_GHOST_CHARGE);
                }
            }
        }
    }
    pub(crate) fn take_evicted_normal(&mut self, id: ObjectId) -> bool {
        if self.evicted_normal.remove(&id) {
            self.charged = self.charged.saturating_sub(EVICTED_GHOST_CHARGE);
            // Lazy cleanup of stale order entries if the queue outgrows the set.
            while let Some(front) = self.evicted_normal_order.front() {
                if self.evicted_normal.contains(front) {
                    break;
                }
                self.evicted_normal_order.pop_front();
            }
            true
        } else {
            false
        }
    }
    /// Evicts the least recently used entries, of any kind, until `charge`
    /// fits. The caller has checked that it fits the allowance.
    fn make_room(&mut self, charge: usize) -> u64 {
        let mut evicted = 0_u64;
        while self.charged > self.capacity - charge {
            let Some(((_, tag, id), ())) = self.ages.pop_first() else {
                if self.evict_one_probation().is_some() {
                    evicted = evicted.saturating_add(1);
                    continue;
                }
                // Drop ghost ids if no live entries remain and room is still needed.
                let Some(oldest) = self.evicted_normal_order.pop_front() else {
                    break;
                };
                if self.evicted_normal.remove(&oldest) {
                    self.charged = self.charged.saturating_sub(EVICTED_GHOST_CHARGE);
                }
                continue;
            };
            let freed = match tag {
                OBJECT => self.objects.remove(&id).map(|(old, _)| {
                    let charge = old.len() + OBJECT_CHARGE;
                    if super::fetch::is_canonical_metadata(&old) {
                        self.charged -= charge;
                        self.note_evicted_normal(id);
                        0
                    } else {
                        charge
                    }
                }),
                LENGTH => self.lengths.remove(&id).map(|_| LENGTH_CHARGE),
                _ => self.portable.remove(&(id, tag)).map(|_| PORTABLE_CHARGE),
            };
            if let Some(freed) = freed {
                self.charged -= freed;
                evicted = evicted.saturating_add(1);
            }
        }
        evicted
    }
    /// The remembered length of one file content root.
    pub(crate) fn length(&mut self, id: ObjectId) -> Option<u64> {
        let (length, age) = self.lengths.get_mut(&id)?;
        self.epoch = self.epoch.saturating_add(1);
        self.ages.remove(&(*age, LENGTH, id));
        *age = self.epoch;
        self.ages.insert((*age, LENGTH, id), ());
        Some(*length)
    }
    /// Remembers one length the provider answered. An allowance too small
    /// for one entry remembers nothing; the provider is then asked each time.
    pub(crate) fn remember_length(&mut self, id: ObjectId, length: u64) -> Option<u64> {
        if !self.fits_entries(LENGTH_CHARGE) || self.lengths.contains_key(&id) {
            return None;
        }
        let evicted = self.make_room(LENGTH_CHARGE);
        self.epoch = self.epoch.saturating_add(1);
        self.charged += LENGTH_CHARGE;
        self.lengths.insert(id, (length, self.epoch));
        self.ages.insert((self.epoch, LENGTH, id), ());
        Some(evicted)
    }
    pub(crate) fn lengths(&self) -> usize {
        self.lengths.len()
    }
    /// The remembered portable metadata of one metadata root and kind.
    pub(crate) fn portable(&mut self, root: ObjectId, kind: InodeKind) -> Option<PortableMetadata> {
        let tag = portable_tag(kind);
        let (metadata, age) = self.portable.get_mut(&(root, tag))?;
        self.epoch = self.epoch.saturating_add(1);
        self.ages.remove(&(*age, tag, root));
        *age = self.epoch;
        self.ages.insert((*age, tag, root), ());
        Some(*metadata)
    }
    /// Remembers one decoded, checked answer. An allowance too small for one
    /// entry remembers nothing; the objects are then read each time.
    pub(crate) fn remember_portable(
        &mut self,
        root: ObjectId,
        kind: InodeKind,
        metadata: PortableMetadata,
    ) -> u64 {
        let tag = portable_tag(kind);
        if !self.fits_entries(PORTABLE_CHARGE) || self.portable.contains_key(&(root, tag)) {
            return 0;
        }
        let evicted = self.make_room(PORTABLE_CHARGE);
        self.epoch = self.epoch.saturating_add(1);
        self.charged += PORTABLE_CHARGE;
        self.portable.insert((root, tag), (metadata, self.epoch));
        self.ages.insert((self.epoch, tag, root), ());
        evicted
    }
    pub(crate) fn portables(&self) -> usize {
        self.portable.len()
    }
    /// The body of a cached object, lent to its reader (#393).
    pub(crate) fn get(
        &mut self,
        id: ObjectId,
        remaining: usize,
    ) -> ContentResult<Option<Arc<Vec<u8>>>> {
        if let Some((value, age)) = self.objects.get_mut(&id) {
            if value.len() > remaining {
                return Err(ContentError::BoundedCapacityExceeded {
                    what: "base cached demand bytes",
                    limit: remaining as u64,
                    actual: value.len() as u64,
                });
            }
            // Cache policy saturation can lose a hit, never reject filesystem work.
            self.epoch = self.epoch.saturating_add(1);
            self.ages.remove(&(*age, OBJECT, id));
            *age = self.epoch;
            self.ages.insert((*age, OBJECT, id), ());
            return Ok(Some(Arc::clone(value)));
        }
        let promote = match self.probation.get_mut(&id) {
            Some((value, _, used)) => {
                if value.len() > remaining {
                    return Err(ContentError::BoundedCapacityExceeded {
                        what: "base cached demand bytes",
                        limit: remaining as u64,
                        actual: value.len() as u64,
                    });
                }
                if !*used {
                    // 1st demand hit: mark used in place; keep original FIFO order.
                    *used = true;
                    return Ok(Some(Arc::clone(value)));
                }
                true
            }
            None => false,
        };
        if promote {
            let (value, seq, _) = self.probation.remove(&id).expect("probation entry");
            self.probation_order.remove(&seq);
            let charge = value.len() + OBJECT_CHARGE;
            self.probation_charged = self.probation_charged.saturating_sub(charge);
            self.epoch = self.epoch.saturating_add(1);
            let out = Arc::clone(&value);
            self.objects.insert(id, (value, self.epoch));
            self.ages.insert((self.epoch, OBJECT, id), ());
            return Ok(Some(out));
        }
        Ok(None)
    }
    /// Borrows a resident cached object no larger than `limit`, running `read`
    /// with its body, which `read` may keep a reference to. When `read`
    /// returns `Ok(Some(_))`, counts as a demand hit (refreshing normal LRU,
    /// marking probation used on 1st hit, and promoting probation to normal
    /// LRU on 2nd hit). Errors from `read` propagate without altering cache
    /// state.
    pub(crate) fn visit_resident<T>(
        &mut self,
        id: ObjectId,
        limit: usize,
        read: impl FnOnce(&Arc<Vec<u8>>) -> ContentResult<Option<T>>,
    ) -> ContentResult<Option<T>> {
        if let Some((value, age)) = self.objects.get_mut(&id) {
            if value.len() > limit {
                return Ok(None);
            }
            let Some(out) = read(value)? else {
                return Ok(None);
            };
            self.epoch = self.epoch.saturating_add(1);
            self.ages.remove(&(*age, OBJECT, id));
            *age = self.epoch;
            self.ages.insert((*age, OBJECT, id), ());
            return Ok(Some(out));
        }
        let outcome = match self.probation.get_mut(&id) {
            Some((value, _, used)) if value.len() <= limit => {
                let Some(out) = read(value)? else {
                    return Ok(None);
                };
                if !*used {
                    *used = true;
                    return Ok(Some(out));
                }
                Some(out)
            }
            _ => None,
        };
        if let Some(out) = outcome {
            let (value, seq, _) = self.probation.remove(&id).expect("probation entry");
            self.probation_order.remove(&seq);
            let charge = value.len() + OBJECT_CHARGE;
            self.probation_charged = self.probation_charged.saturating_sub(charge);
            self.epoch = self.epoch.saturating_add(1);
            self.objects.insert(id, (value, self.epoch));
            self.ages.insert((self.epoch, OBJECT, id), ());
            return Ok(Some(out));
        }
        Ok(None)
    }
    /// A cached object's canonical length, without a copy or a recency
    /// update (#272).
    pub(crate) fn canonical_len(&self, id: ObjectId) -> Option<usize> {
        self.objects
            .get(&id)
            .map(|(value, _)| value.len())
            .or_else(|| self.probation.get(&id).map(|(value, _, _)| value.len()))
    }
    /// Whether the object is cached and no longer than `limit`.
    pub(crate) fn within(&self, id: ObjectId, limit: usize) -> bool {
        self.objects
            .get(&id)
            .is_some_and(|(value, _)| value.len() <= limit)
            || self
                .probation
                .get(&id)
                .is_some_and(|(value, _, _)| value.len() <= limit)
    }
    pub(crate) fn insert(&mut self, id: ObjectId, value: Arc<Vec<u8>>) -> u64 {
        let length = value.len();
        self.place(id, length, || value).unwrap_or(0)
    }
    /// Places one speculative small-file prefetch into the bounded FIFO
    /// probation segment (`<= capacity / 4`). Returns the number evicted.
    pub(crate) fn insert_probation(
        &mut self,
        id: ObjectId,
        value: Arc<Vec<u8>>,
        used: bool,
    ) -> u64 {
        let Some(charge) = value.len().checked_add(OBJECT_CHARGE) else {
            return 0;
        };
        if !self.fits_entries(charge)
            || charge > self.probation_limit
            || self.objects.contains_key(&id)
            || self.probation.contains_key(&id)
        {
            return 0;
        }
        let _ = self.take_evicted_normal(id);
        let mut evicted = 0_u64;
        // At 1/4 probation limit, evict only oldest FIFO probation entries so
        // speculative payloads can never displace more than 1/4 of normal LRU.
        while self.probation_charged > self.probation_limit - charge {
            if self.evict_one_probation().is_none() {
                return evicted;
            }
            evicted = evicted.saturating_add(1);
        }
        // Under the 1/4 probation limit, evict normal LRU if total allowance is full.
        if self.charged > self.capacity - charge {
            evicted = evicted.saturating_add(self.make_room(charge));
        }
        if self.charged + charge > self.capacity
            || self.probation_charged + charge > self.probation_limit
        {
            return evicted;
        }
        self.epoch = self.epoch.saturating_add(1);
        self.probation_charged += charge;
        self.charged += charge;
        self.probation.insert(id, (value, self.epoch, used));
        self.probation_order.insert(self.epoch, id);
        evicted
    }
    /// Sibling metadata is reserved by the stream owner and cannot be evicted
    /// by an object, length or decoded portable attribute admission.
    fn fits_entries(&self, charge: usize) -> bool {
        charge <= self.capacity - self.sibling_bytes
    }

    /// Retains one object of `length` bytes and returns what it evicted, or
    /// nothing when it is already cached or larger than the allowance.
    /// `value` is taken only when the object is retained.
    fn place(
        &mut self,
        id: ObjectId,
        length: usize,
        value: impl FnOnce() -> Arc<Vec<u8>>,
    ) -> Option<u64> {
        // Charge canonical bytes and a conservative bookkeeping allowance.
        // This is logical accounting, not a measured allocator/RSS bound.
        let charge = length.checked_add(OBJECT_CHARGE)?;
        if !self.fits_entries(charge) || self.objects.contains_key(&id) {
            return None;
        }
        if let Some((old, seq, _)) = self.probation.remove(&id) {
            self.probation_order.remove(&seq);
            let old_charge = old.len() + OBJECT_CHARGE;
            self.probation_charged = self.probation_charged.saturating_sub(old_charge);
            self.charged = self.charged.saturating_sub(old_charge);
        }
        let _ = self.take_evicted_normal(id);
        let evicted = self.make_room(charge);
        self.epoch = self.epoch.saturating_add(1);
        self.charged += charge;
        self.objects.insert(id, (value(), self.epoch));
        self.ages.insert((self.epoch, OBJECT, id), ());
        Some(evicted)
    }
    pub(crate) fn charged(&self) -> usize {
        self.charged
    }
    pub(crate) fn capacity(&self) -> usize {
        self.capacity
    }
    pub(crate) fn entries(&self) -> usize {
        self.objects.len() + self.probation.len()
    }
}

/// A shared body as the owned bytes a `Vec` caller takes: the body itself
/// when nothing else holds it, else one copy (#393).
pub(crate) fn owned(body: Arc<Vec<u8>>) -> Vec<u8> {
    Arc::try_unwrap(body).unwrap_or_else(|body| body.as_ref().clone())
}

pub(super) const CANONICAL_BYTES: usize = 16 * 1024 * 1024;

/// A fetched object against the identity demanded for it. The object's own
/// identity is the hash of its bytes, taken once where they were read, so
/// nothing is hashed here.
pub(crate) fn check_verified(id: ObjectId, object: &VerifiedObject) -> ContentResult<()> {
    if object.len() > CANONICAL_BYTES {
        return Err(ContentError::ObjectLimitExceeded {
            limit: CANONICAL_BYTES,
            actual: object.len(),
        });
    }
    if object.id() != id {
        return Err(ContentError::IdentityMismatch);
    }
    Ok(())
}
