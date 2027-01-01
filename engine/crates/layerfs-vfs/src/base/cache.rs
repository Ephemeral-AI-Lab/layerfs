//! Bounded immutable-object cache. Eviction never changes authoritative state.
//!
//! An entry holds the one body every reader of that object shares (#393): a
//! hit lends the body and copies nothing. Eviction drops the cache's own
//! reference and its charge; a reader that still holds the body keeps those
//! bytes alive outside the charge, for as long as it holds them.
use layerfs_content::filesystem::tree::attribute::PortableMetadata;
use layerfs_content::object::{inode_leaf::InodeKind, IdentityMap, Recency};
use layerfs_content::policy::WHOLE_FILE_CANONICAL_OVERHEAD;
use layerfs_content::{
    ContentError, ContentResult, FinalizedObject, ObjectId, ObjectRole, VerifiedObject,
};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Mutex},
};

pub(crate) struct State {
    pub(crate) cache: Cache,
    pub(crate) work: crate::ClientWork,
    /// Sequential read streams its clients follow, for read-ahead.
    pub(crate) streams: crate::base::streams::Streams,
    /// Walks of base directories its clients follow, for theirs.
    pub(crate) walks: crate::base::walk::Walks,
    /// Sequential scans of multi-leaf directories, for bounded leaf read-ahead.
    pub(crate) scans: crate::base::walk::DirScans,
    /// The directories whose files were asked for last, for looks that go back.
    pub(crate) folders: crate::base::walk::Folders,
}
impl State {
    /// `ids`, counted as one demand, when they are a batch for `root`: itself
    /// first, and others with it.
    pub(crate) fn demanded(&mut self, root: ObjectId, ids: Vec<ObjectId>) -> Option<Vec<ObjectId>> {
        if ids.len() < 2 || ids[0] != root {
            return None;
        }
        self.work.cache_misses = self.work.cache_misses.saturating_add(ids.len() as u64);
        self.work.upstream_batches = self.work.upstream_batches.saturating_add(1);
        Some(ids)
    }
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
    /// The threads its clients' read-aheads behind the reads run on (#413).
    pub(crate) fetchers: crate::base::fetchers::Fetchers,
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
                streams: Default::default(),
                walks: Default::default(),
                scans: Default::default(),
                folders: Default::default(),
                work: crate::ClientWork::default(),
            }),
            decoded: layerfs_content::filesystem::tree::pages::decoded::DecodedPages::new(decoded),
            inodes: crate::base::inode_memo::InodeMemo::new(bytes),
            fetchers: Default::default(),
        }
    }
    /// Calls `paused` once whenever a thread that fetches behind the reads
    /// (#413) has had nothing to fetch for a second: what the cache dropped
    /// can be given back to the system. Only the first call is kept.
    pub fn on_read_pause(&self, paused: impl Fn() + Send + Sync + 'static) {
        self.fetchers.on_pause(Box::new(paused));
    }
    /// Decoded tree and file mapping pages kept inside this cache's budget.
    pub fn decoded_pages(
        &self,
    ) -> &layerfs_content::filesystem::tree::pages::decoded::DecodedPages {
        &self.decoded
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
        let staged: Vec<(ObjectId, Constructed, bool)> = order
            .into_iter()
            .filter_map(|id| {
                let item = objects.remove(&id)?;
                let metadata = match &item {
                    Constructed::Object(value) => super::fetch::is_canonical_metadata(value),
                    Constructed::Length(_) => false,
                };
                Some((id, item, metadata))
            })
            .collect();
        let mut state = self
            .state
            .lock()
            .map_err(|_| ContentError::ProviderFailure {
                what: "base cache owner",
            })?;
        // Emission order: the root and the pages above the changed leaves
        // are placed last and are evicted last.
        for (id, item, metadata) in staged {
            let evictions = match item {
                Constructed::Object(value) => {
                    let length = value.len() as u64;
                    let placed = state
                        .cache
                        .place_with_kind(id, value.len(), metadata, || Arc::new(value));
                    if placed.is_some() {
                        state.work.seeded_objects = state.work.seeded_objects.saturating_add(1);
                        state.work.seeded_bytes = state.work.seeded_bytes.saturating_add(length);
                    }
                    placed
                }
                Constructed::Length(length) => {
                    let placed = state.cache.remember_length(id, length);
                    if placed.is_some() {
                        state.work.seeded_lengths = state.work.seeded_lengths.saturating_add(1);
                    }
                    placed
                }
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
/// What an entry in the order of use is: an object, a length, or the portable
/// metadata of an inode of one kind.
const OBJECT: u8 = 0;
const LENGTH: u8 = 1;
const METADATA_OBJECT: u8 = 5;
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
/// The share of a full cache allowance speculative sibling prefetches may
/// keep (`capacity / 4`: 16 MiB on a 64 MiB daemon, 4 MiB on a 16 MiB
/// Store-service cache). Room nobody else needs they use beyond it (#412).
const PROBATION_DIVISOR: usize = 4;
/// What a table of 2,048 places holds, about 100 KiB: it keeps its size.
const KEPT_ENTRIES: usize = 1_792;
/// Gives back the places of evicted entries, which a table keeps by itself.
/// A table moves every entry it holds to change its size. So this waits until
/// three quarters are gone: that is more than it then moves, and the table
/// takes about the bytes its entries are charged. It keeps room for as many
/// again.
fn give_back<V>(entries: &mut IdentityMap<V>) {
    if entries.capacity() > KEPT_ENTRIES && entries.len() < entries.capacity() / 4 {
        entries.shrink_to(KEPT_ENTRIES.max(2 * entries.len()));
    }
}

pub(crate) struct Cache {
    /// Each body and its place in `order`.
    objects: IdentityMap<(Arc<Vec<u8>>, u32)>,
    /// Speculative small-file sibling prefetches: `(bytes, fifo_seq, used)`.
    /// They may use the allowance's free room; what they hold past
    /// `probation_limit` (`capacity / 4`) leaves first when anything needs
    /// it. Evicted in insertion FIFO order; 1st demand hit marks
    /// `used = true` in place, 2nd demand hit promotes into normal LRU
    /// (`objects`).
    probation: IdentityMap<(Arc<Vec<u8>>, u64, bool)>,
    probation_order: BTreeMap<u64, ObjectId>,
    probation_charged: usize,
    probation_limit: usize,
    speculative_unused_evictions: u64,
    /// Logical lengths of regular files by content root: the Store's own
    /// answer, a pure function of that immutable root. They are charged to
    /// the same allowance and evicted in the same order as the objects.
    lengths: IdentityMap<(u64, u32)>,
    /// Checked portable mode and mtime by metadata root and inode kind: a
    /// pure function of that immutable root, decoded once from objects this
    /// cache's client authenticated. Charged and evicted like a length.
    portable: BTreeMap<(ObjectId, u8), (PortableMetadata, u32)>,
    /// Objects, lengths and portable metadata in the order they were last
    /// used: what each entry is and its identity.
    order: Recency<(u8, ObjectId)>,
    /// Bounded FIFO of recently evicted canonical metadata object ids.
    evicted_normal: BTreeSet<ObjectId>,
    evicted_normal_order: VecDeque<ObjectId>,
    evicted_ghost_limit: usize,
    /// Bytes charged to sibling groups, bindings, indexes and names (at most
    /// `capacity / 16`).
    sibling_bytes: usize,
    capacity: usize,
    charged: usize,
    /// Counts the prefetches placed in probation: their order there.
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
            objects: IdentityMap::default(),
            probation: IdentityMap::default(),
            probation_order: BTreeMap::new(),
            probation_charged: 0,
            probation_limit: capacity / PROBATION_DIVISOR,
            speculative_unused_evictions: 0,
            lengths: IdentityMap::default(),
            portable: BTreeMap::new(),
            order: Recency::default(),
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
    /// Evicts the oldest of probation until `charge` fits the allowance or
    /// no more than `keep` is left there.
    fn shrink_probation(&mut self, charge: usize, keep: usize) -> u64 {
        let mut evicted = 0_u64;
        while self.charged > self.capacity - charge && self.probation_charged > keep {
            if self.evict_one_probation().is_none() {
                break;
            }
            evicted = evicted.saturating_add(1);
        }
        if evicted > 0 {
            give_back(&mut self.probation);
        }
        evicted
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
    /// Takes the least recently used entry, of any kind, out of the order.
    fn take_oldest(&mut self) -> Option<(u8, ObjectId)> {
        self.order.pop_oldest(|(tag, id), to| {
            let place = match tag {
                OBJECT | METADATA_OBJECT => self.objects.get_mut(&id).map(|(_, place)| place),
                LENGTH => self.lengths.get_mut(&id).map(|(_, place)| place),
                _ => self.portable.get_mut(&(id, tag)).map(|(_, place)| place),
            };
            if let Some(place) = place {
                *place = to;
            }
        })
    }
    /// Evicts what probation holds past its limit, oldest first, then the
    /// least recently used entries, of any kind, until `charge` fits. The
    /// caller has checked that it fits the allowance.
    fn make_room(&mut self, charge: usize) -> u64 {
        let mut evicted = self.shrink_probation(charge, self.probation_limit);
        let mut evicted_probation = false;
        let mut evicted_objects = false;
        let mut evicted_lengths = false;
        while self.charged > self.capacity - charge {
            let Some((tag, id)) = self.take_oldest() else {
                if self.evict_one_probation().is_some() {
                    evicted_probation = true;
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
                OBJECT | METADATA_OBJECT => self.objects.remove(&id).map(|(old, _)| {
                    evicted_objects = true;
                    let charge = old.len() + OBJECT_CHARGE;
                    if tag == METADATA_OBJECT {
                        self.charged -= charge;
                        self.note_evicted_normal(id);
                        0
                    } else {
                        charge
                    }
                }),
                LENGTH => self.lengths.remove(&id).map(|_| {
                    evicted_lengths = true;
                    LENGTH_CHARGE
                }),
                _ => self.portable.remove(&(id, tag)).map(|_| PORTABLE_CHARGE),
            };
            if let Some(freed) = freed {
                self.charged -= freed;
                evicted = evicted.saturating_add(1);
            }
        }
        if evicted_objects {
            give_back(&mut self.objects);
        }
        if evicted_probation {
            give_back(&mut self.probation);
        }
        if evicted_lengths {
            give_back(&mut self.lengths);
        }
        evicted
    }
    /// The remembered length of one file content root.
    pub(crate) fn length(&mut self, id: ObjectId) -> Option<u64> {
        let (length, place) = self.lengths.get(&id)?;
        self.order.touch(*place);
        Some(*length)
    }
    /// Remembers one length the provider answered. An allowance too small
    /// for one entry remembers nothing; the provider is then asked each time.
    pub(crate) fn remember_length(&mut self, id: ObjectId, length: u64) -> Option<u64> {
        if !self.fits_entries(LENGTH_CHARGE) || self.lengths.contains_key(&id) {
            return None;
        }
        let evicted = self.make_room(LENGTH_CHARGE);
        self.charged += LENGTH_CHARGE;
        let place = self.order.add((LENGTH, id));
        self.lengths.insert(id, (length, place));
        Some(evicted)
    }
    pub(crate) fn lengths(&self) -> usize {
        self.lengths.len()
    }
    /// The remembered portable metadata of one metadata root and kind.
    pub(crate) fn portable(&mut self, root: ObjectId, kind: InodeKind) -> Option<PortableMetadata> {
        let (metadata, place) = self.portable.get(&(root, portable_tag(kind)))?;
        self.order.touch(*place);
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
        self.charged += PORTABLE_CHARGE;
        let place = self.order.add((tag, root));
        self.portable.insert((root, tag), (metadata, place));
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
        if let Some((value, place)) = self.objects.get(&id) {
            if value.len() > remaining {
                return Err(ContentError::BoundedCapacityExceeded {
                    what: "base cached demand bytes",
                    limit: remaining as u64,
                    actual: value.len() as u64,
                });
            }
            self.order.touch(*place);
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
            let out = Arc::clone(&value);
            self.objects
                .insert(id, (value, self.order.add((OBJECT, id))));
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
        if let Some((value, place)) = self.objects.get(&id) {
            if value.len() > limit {
                return Ok(None);
            }
            let Some(out) = read(value)? else {
                return Ok(None);
            };
            self.order.touch(*place);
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
            self.objects
                .insert(id, (value, self.order.add((OBJECT, id))));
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
    /// Whether the object is cached; it then counts as used now, or in
    /// probation as put there now. What fetches ahead of the reads asks this of
    /// the objects the next reads come to, so that those it fetches push out
    /// older ones and not these (#412).
    pub(crate) fn hold(&mut self, id: ObjectId) -> bool {
        if let Some((_, place)) = self.objects.get(&id) {
            self.order.touch(*place);
            return true;
        }
        let Some((_, at, _)) = self.probation.get_mut(&id) else {
            return false;
        };
        self.epoch = self.epoch.saturating_add(1);
        self.probation_order
            .remove(&std::mem::replace(at, self.epoch));
        self.probation_order.insert(self.epoch, id);
        true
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
        let metadata = super::fetch::is_canonical_metadata(&value);
        self.insert_with_kind(id, value, metadata)
    }
    pub(crate) fn insert_with_kind(
        &mut self,
        id: ObjectId,
        value: Arc<Vec<u8>>,
        metadata: bool,
    ) -> u64 {
        let length = value.len();
        self.place_with_kind(id, length, metadata, || value)
            .unwrap_or(0)
    }
    /// Places one speculative small-file prefetch into the FIFO probation
    /// segment: into free room, or in a full allowance within its limit
    /// (`capacity / 4`). Returns the number evicted.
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
        // In a full allowance and at its limit, probation makes room for
        // itself, so speculative payloads never displace more than that limit
        // of what is used; below it, the least recently used entries do.
        let mut evicted = self.shrink_probation(charge, self.probation_limit - charge);
        evicted = evicted.saturating_add(self.make_room(charge));
        if self.charged + charge > self.capacity {
            return evicted;
        }
        self.epoch = self.epoch.saturating_add(1);
        self.probation_charged += charge;
        self.charged += charge;
        self.probation.insert(id, (value, self.epoch, used));
        self.probation_order.insert(self.epoch, id);
        evicted
    }
    /// Places one small file a batch fetched, in probation. One that a `long`
    /// run fetched is placed like a file read alone while probation holds more
    /// than its limit and gives the room: so a part of a tree larger than the
    /// allowance stays from one pass to the next, and nothing in use leaves for
    /// it (#412). A shorter run may end before it reads what it fetched, so
    /// that stays a guess and is the first to leave.
    pub(crate) fn insert_ahead(
        &mut self,
        id: ObjectId,
        value: Arc<Vec<u8>>,
        long: bool,
        used: bool,
    ) -> u64 {
        if long && self.probation_charged > self.probation_limit {
            return self.insert_with_kind(id, value, false);
        }
        self.insert_probation(id, value, used)
    }
    /// Sibling metadata is reserved by the stream owner and cannot be evicted
    /// by an object, length or decoded portable attribute admission.
    fn fits_entries(&self, charge: usize) -> bool {
        charge <= self.capacity - self.sibling_bytes
    }

    /// Retains one object of `length` bytes and returns what it evicted, or
    /// nothing when it is already cached or larger than the allowance.
    /// `value` is taken only when the object is retained.
    fn place_with_kind(
        &mut self,
        id: ObjectId,
        length: usize,
        metadata: bool,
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
        self.charged += charge;
        let tag = if metadata { METADATA_OBJECT } else { OBJECT };
        let place = self.order.add((tag, id));
        self.objects.insert(id, (value(), place));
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
