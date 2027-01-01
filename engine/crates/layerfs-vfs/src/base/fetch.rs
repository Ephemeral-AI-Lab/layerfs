//! Authenticated canonical acquisition and exact immutable cache keys.
use crate::base::streams::{batch, is_small, Binding, SIBLING_PREFETCH_MIN_CACHE};
pub(super) use crate::cache::CANONICAL_BYTES;
use crate::cache::{check_verified, owned, CanonicalCache};
use layerfs_content::file::mapping::CHUNK_MAGIC;
use layerfs_content::filesystem::tree::attribute::{
    read_portable, AttributeReadWork, PortableMetadata,
};
use layerfs_content::object::inode_leaf::{InodeKind, InodeMetadata};
use layerfs_content::object::{deferred, AheadBatch, AheadResult};
use layerfs_content::{
    AuthenticatedObjects, ContentError, ContentResult, ObjectId, SharedSlice, VerifiedObject,
};
use std::ops::Range;
use std::sync::{atomic::AtomicBool, Arc};

pub(super) const DEMAND_IDS: usize = 4096;
pub(super) const DEMAND_BYTES: usize = 32 * 1024 * 1024;

/// Largest object a memory-only read answers. Such a read runs inside an owner
/// job; a larger object is left to the ordinary demand outside it.
const RESIDENT_BYTES: usize = 64 * 1024;

/// Bounded cumulative object observations; no hidden namespace inventory.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ClientWork {
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub upstream_batches: u64,
    pub authenticated_bytes: u64,
    pub evictions: u64,
    pub charged_cache_bytes: usize,
    pub cached_objects: usize,
    /// File lengths currently remembered. Each is charged to the cache
    /// allowance and counted in `charged_cache_bytes`, not in `cached_objects`.
    pub file_lengths: usize,
    /// Metadata roots whose portable mode and mtime were decoded from their
    /// objects: a remembered answer was absent.
    pub portable_metadata_reads: u64,
    /// Portable mode and mtime answers currently remembered. Each is charged
    /// to the cache allowance like a file length.
    pub portable_metadata: usize,
    /// Objects a published Commit constructed that were placed in the cache
    /// without a Store read. They are not misses and not authenticated bytes.
    pub seeded_objects: u64,
    /// Canonical bytes of those objects.
    pub seeded_bytes: u64,
    /// Whole-file lengths a published Commit constructed that were
    /// remembered without a Store demand.
    pub seeded_lengths: u64,
    /// Upstream batches issued by the read path to fetch whole-file payload
    /// roots (demand miss or sibling prefetch).
    pub payload_batches: u64,
    /// Authenticated canonical bytes fetched in those whole-file payload batches.
    pub payload_bytes: u64,
    /// Speculative probation entries evicted without ever receiving a demand hit.
    pub speculative_unused_evictions: u64,
    /// Demand misses on previously evicted canonical metadata objects (a
    /// bounded 4,096-id history, charged to the cache).
    pub metadata_redemands: u64,
    /// Successful object batches containing metadata. Mixed batches can also
    /// count as payload batches. File lengths use the Store's length port.
    pub metadata_batches: u64,
    /// Objects re-hashed by the default `read_verified_*` /
    /// `read_siblings_verified` fallback because the upstream provider did not
    /// supply pre-verified objects.
    pub default_verified_fallbacks: u64,
    /// Read-aheads a thread accepted and ran, in the background behind the
    /// read that planned them (#413). A fetch whose thread could not start is
    /// not counted here; it is counted in `read_ahead_failures`.
    pub background_read_aheads: u64,
    /// Background read-aheads that failed: the fetch returned an error,
    /// panicked, or its thread could not start. Each was one attempt: it
    /// fails no read by itself, and nothing is retried; a Store reader that
    /// keeps the failure (an unknown outcome) refuses its later demands. A
    /// cancelled one is not counted.
    pub read_ahead_failures: u64,
    /// The shared decoded-page cache's hits, misses, evictions and charge.
    pub decoded: layerfs_content::filesystem::tree::pages::decoded::DecodedWork,
}
/// A Store port where the first ID is demanded by the caller and the rest
/// are speculative. The port retains the original demanded or batch-wide
/// failure in the operation's custody; sibling-only errors stay per object.
pub trait SiblingReads: Send + Sync {
    fn read_siblings(&self, ids: &[ObjectId]) -> ContentResult<Vec<ContentResult<Vec<u8>>>>;

    /// [`Self::read_siblings`] with each object carrying the identity its
    /// bytes were hashed to where they were read
    /// ([`AuthenticatedObjects::read_verified_each`]). The default verifies
    /// the answers; a port whose reads already hash them overrides this and
    /// answers its own result.
    fn read_siblings_verified(
        &self,
        ids: &[ObjectId],
    ) -> ContentResult<Vec<ContentResult<VerifiedObject>>> {
        let values = self.read_siblings(ids)?;
        if values.len() != ids.len() {
            return Err(ContentError::BatchCardinality {
                requested: ids.len(),
                returned: values.len(),
            });
        }
        Ok(values
            .into_iter()
            .zip(ids)
            .map(|(value, id)| {
                value.and_then(|bytes| layerfs_content::object::verify_default_fallback(*id, bytes))
            })
            .collect())
    }

    /// A tail error may later become a demand. Keep its original cause until then.
    fn read_ahead_verified(
        &self,
        ids: &[ObjectId],
    ) -> ContentResult<Vec<AheadResult<VerifiedObject>>> {
        Ok(self
            .read_siblings_verified(ids)?
            .into_iter()
            .map(|r| r.map_err(deferred))
            .collect())
    }

    /// A client over the same reads and cache for what the operation may turn
    /// out not to need: an object's own failure there is not the operation's.
    /// One of a whole demand is, so nothing is asked for again. `None` from a
    /// port that keeps no failure.
    fn guessing(&self) -> Option<Arc<CanonicalClient>> {
        None
    }
}

/// Makes a source over the same Store whose demands have custody of their
/// own, for a read-ahead that runs in the background (#413).
pub type FreshSource = Arc<dyn Fn() -> Arc<dyn AuthenticatedObjects + Send + Sync> + Send + Sync>;

/// A runtime-backed authenticated object provider with bounded immutable caching.
/// Upstream implements its public demand-window/authority contract; allocation
/// before upstream returns remains that provider's responsibility.
pub struct CanonicalClient {
    pub(super) source: Arc<dyn AuthenticatedObjects + Send + Sync>,
    sibling_reads: Option<Arc<dyn SiblingReads>>,
    pub(super) cache: Arc<CanonicalCache>,
    pub(super) lengths: Option<Arc<dyn crate::FileLengths + Send + Sync>>,
    /// Answers only from the cache: no upstream demand is ever made.
    pub(super) resident: bool,
    /// Where a background read-ahead gets its source, and whether that
    /// source's reader is closing; none reads ahead inside the read that
    /// plans it.
    pub(super) fresh: Option<(FreshSource, Arc<AtomicBool>)>,
}
/// The upstream of a memory-only client. It is never asked.
struct NoUpstream;
impl AuthenticatedObjects for NoUpstream {
    fn read_canonical_batch(&self, _: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        Err(NOT_RESIDENT)
    }
}
const NOT_RESIDENT: ContentError = ContentError::ProviderFailure {
    what: "base object not resident",
};
impl CanonicalClient {
    /// A client over objects already in `cache`, with no provider and no
    /// length provider: it answers a file length only when the cache
    /// remembers it. A demand for anything else fails without I/O, and
    /// without counting a miss: the ordinary demand that follows counts it.
    pub fn resident(cache: Arc<CanonicalCache>) -> Self {
        Self {
            source: Arc::new(NoUpstream),
            sibling_reads: None,
            cache,
            lengths: None,
            resident: true,
            fresh: None,
        }
    }
    /// Selects a cache allowance. A large object can bypass cache without refusal.
    pub fn new(source: Arc<dyn AuthenticatedObjects + Send + Sync>, cache_bytes: usize) -> Self {
        Self::with_cache(source, None, Arc::new(CanonicalCache::new(cache_bytes)))
    }
    /// Adds the owning trusted Store-length port without payload classification.
    /// Missing capability fails explicitly; no FileView/stat fallback is used.
    pub fn with_lengths(
        source: Arc<dyn AuthenticatedObjects + Send + Sync>,
        lengths: Arc<dyn crate::FileLengths + Send + Sync>,
        cache_bytes: usize,
    ) -> Self {
        Self::with_cache(
            source,
            Some(lengths),
            Arc::new(CanonicalCache::new(cache_bytes)),
        )
    }
    /// Uses one existing cache allowance with this operation's owning providers.
    ///
    /// Provider failure/partial-result custody remains on the supplied source;
    /// it is never placed in the shared cache. The caller must authorize the
    /// operation and restrict cache sharing to its declared authorization context.
    /// Cached immutable identity alone supplies no authority or revocation fence.
    pub fn with_cache(
        source: Arc<dyn AuthenticatedObjects + Send + Sync>,
        lengths: Option<Arc<dyn crate::FileLengths + Send + Sync>>,
        cache: Arc<CanonicalCache>,
    ) -> Self {
        Self {
            source,
            sibling_reads: None,
            cache,
            lengths,
            resident: false,
            fresh: None,
        }
    }
    /// Supplies the admitted operation's grouped read port.
    pub fn with_sibling_reads(mut self, reads: Arc<dyn SiblingReads>) -> Self {
        self.sibling_reads = Some(reads);
        self
    }
    /// Lets a sequential read fetch its stream's later windows in the
    /// background, through a source `fresh` makes for each fetch (#413).
    /// Once `closing` is set those fetches are cancelled: none starts, and a
    /// running one demands nothing more.
    pub fn with_fresh_source(mut self, fresh: FreshSource, closing: Arc<AtomicBool>) -> Self {
        self.fresh = Some((fresh, closing));
        self
    }

    /// This client for reads its operation did not ask for
    /// ([`SiblingReads::guessing`]).
    pub(crate) fn guessing(self: &Arc<Self>) -> Arc<Self> {
        let reads = self.sibling_reads.as_ref();
        let guessing = reads.and_then(|reads| reads.guessing());
        guessing.unwrap_or_else(|| self.clone())
    }

    /// The objects one demand fetches for a read of the file `root` that goes
    /// through small files in order, `root` first: with it those after it in
    /// its folder or, where their names are not remembered, in its run, which
    /// `numbered` lists by their inode numbers. The second answer tells whether
    /// that run is a long one ([`Runs::ahead`]). None when the file is cached or
    /// read alone.
    ///
    /// [`Runs::ahead`]: super::runs::Runs::ahead
    fn plan_small_files(
        &self,
        file: Binding,
        root: ObjectId,
        numbered: impl FnOnce(Range<u64>) -> Vec<(u64, ObjectId)>,
    ) -> ContentResult<Option<(Vec<ObjectId>, bool)>> {
        let ahead = {
            let mut state = self.state()?;
            let state = &mut *state;
            if state.cache.capacity() < SIBLING_PREFETCH_MIN_CACHE {
                return Ok(None);
            }
            if state.cache.within(root, usize::MAX) {
                state.streams.note_small_file_read(file);
                return Ok(None);
            }
            let limit = state.cache.probation_limit() as u64;
            let cached = |id| state.cache.hold(id);
            if let Some(ids) = state.streams.plan_sibling_batch(file, limit, cached) {
                return Ok(state.demanded(root, ids).map(|ids| (ids, false)));
            }
            if !state.cache.length(root).is_none_or(is_small) {
                return Ok(None);
            }
            state.streams.runs.ahead(file)
        };
        let Some((numbers, long)) = ahead else {
            return Ok(None);
        };
        let files = numbered(numbers);

        let mut state = self.state()?;
        let state = &mut *state;
        let small: Vec<(u64, ObjectId, Option<u64>)> = (files.into_iter())
            .map(|(serial, id)| (serial, id, state.cache.length(id)))
            .filter(|(_, _, length)| length.is_none_or(is_small))
            .collect();
        let first = small.first().map(|(serial, ..)| *serial);
        let ids = if first == Some(file.1) {
            let known = |(_, id, length): &(_, _, Option<u64>)| Some((*id, (*length)?));
            let limit = state.cache.probation_limit() as u64;
            let cached = |id| state.cache.hold(id);
            batch(small.iter().filter_map(known), limit, cached)
        } else {
            Vec::new()
        };
        let fetched = ids.len().saturating_sub(1);
        state.streams.runs.looked(file, first, fetched);
        Ok(state.demanded(root, ids).map(|ids| (ids, long)))
    }

    /// When a batch of small files read in order owns the requested root, its
    /// exact result belongs to the read. Only successful siblings are kept.
    /// `numbered` is [`Self::plan_small_files`]'s.
    pub(crate) fn sibling_file_root(
        &self,
        binding: Binding,
        root: ObjectId,
        numbered: impl FnOnce(Range<u64>) -> Vec<(u64, ObjectId)>,
    ) -> ContentResult<Option<Arc<Vec<u8>>>> {
        if self.resident || (self.sibling_reads.is_none() && !self.source.reads_each_at_once()) {
            return Ok(None);
        }
        let Some((batch, long)) = self.plan_small_files(binding, root, numbered)? else {
            return Ok(None);
        };
        // One attempt, outside the cache lock. A demand-wide failure cannot
        // be attributed to a sibling and is returned without resending.
        let fallbacks_before = layerfs_content::object::default_verified_fallbacks();
        let values = match &self.sibling_reads {
            Some(reads) => reads.read_siblings_verified(&batch)?,
            None => self.source.read_verified_each(&batch)?,
        };
        let fallbacks =
            layerfs_content::object::default_verified_fallbacks().saturating_sub(fallbacks_before);
        if values.len() != batch.len() {
            return Err(ContentError::BatchCardinality {
                requested: batch.len(),
                returned: values.len(),
            });
        }
        let mut items = batch.into_iter().zip(values);
        let (_, demanded) = items.next().ok_or(ContentError::MissingObject)?;
        let canonical = demanded?;
        check_verified(root, &canonical)?;
        let whole = layerfs_content::whole_file_payload(canonical.as_bytes())?.is_some();
        let mut bytes = canonical.len();
        let siblings: Vec<_> = items
            .filter_map(|(id, result)| {
                let value = result.ok()?;
                if bytes.saturating_add(value.len())
                    > super::streams::SIBLING_PREFETCH_BYTES as usize
                    || check_verified(id, &value).is_err()
                    || layerfs_content::whole_file_payload(value.as_bytes())
                        .ok()
                        .flatten()
                        .is_none()
                {
                    return None;
                }
                bytes += value.len();
                Some((id, value))
            })
            .collect();

        let mut state = self.state()?;
        let mut observed = Acquired::default();
        let canonical = Arc::new(canonical.into_bytes());
        observed.add(&canonical);
        let kept = Arc::clone(&canonical);
        let evictions = match whole {
            true => state.cache.insert_ahead(root, kept, long, true),
            false => state.cache.insert(root, kept),
        };
        state.work.evictions = state.work.evictions.saturating_add(evictions);
        for (id, value) in siblings {
            observed.add(value.as_bytes());
            let value = Arc::new(value.into_bytes());
            let evictions = state.cache.insert_ahead(id, value, long, false);
            state.work.evictions = state.work.evictions.saturating_add(evictions);
        }
        observed.default_verified_fallbacks = fallbacks;
        observed.record(&mut state.work);
        Ok(Some(canonical))
    }

    /// Bounded cumulative acquisition counters and logical cache charge.
    pub fn diagnostics(&self) -> ContentResult<ClientWork> {
        self.cache.diagnostics()
    }
    /// Whether this client answers from memory only.
    pub(crate) const fn is_resident(&self) -> bool {
        self.resident
    }
    /// Logical byte allowance of this client's shared cache, or 0 if poisoned.
    pub(crate) fn cache_capacity(&self) -> usize {
        self.state().map_or(0, |state| state.cache.capacity())
    }
    /// Answers one bounded slice of a resident whole-file payload (`<= 64 KiB`)
    /// as a range of the cached body, shared and not copied (#393), with the
    /// payload's length, without touching the Store. Counts as a demand hit
    /// (participating in probation promotion) and advances sequential sibling
    /// tracking when `offset == 0 && length > 0`. Returns `Ok(None)` if not
    /// resident, larger than `RESIDENT_BYTES`, or chunked; framing errors
    /// propagate instead of being swallowed.
    pub(crate) fn resident_whole_file_slice(
        &self,
        binding: Binding,
        root: ObjectId,
        offset: u64,
        length: u32,
    ) -> ContentResult<Option<(SharedSlice, u64)>> {
        if !self.resident {
            return Ok(None);
        }
        let mut state = self.state()?;
        let found = state
            .cache
            .visit_resident(root, RESIDENT_BYTES, |canonical| {
                let Some(payload) = layerfs_content::file::whole_file_payload(canonical)? else {
                    return Ok(None);
                };
                let total = payload.len() as u64;
                let at = canonical.len() - payload.len();
                let start = offset.min(total) as usize;
                let end = offset.saturating_add(u64::from(length)).min(total) as usize;
                SharedSlice::new(Arc::clone(canonical), at + start..at + end)
                    .map(|slice| Some((slice, total)))
                    .ok_or(ContentError::InvalidRecord("whole-file range"))
            })?;
        if found.is_some() {
            state.work.cache_hits = state.work.cache_hits.saturating_add(1);
            if offset == 0 && length > 0 {
                state.streams.note_small_file_read(binding);
            }
        }
        Ok(found)
    }
    pub(super) fn state(&self) -> ContentResult<std::sync::MutexGuard<'_, crate::cache::State>> {
        self.cache
            .state
            .lock()
            .map_err(|_| ContentError::ProviderFailure {
                what: "base cache owner",
            })
    }
    /// The checked portable mode and mtime of one inode's metadata root. It
    /// is a pure function of that immutable root and the inode kind, so an
    /// answer decoded once from objects this client authenticated is
    /// remembered in the cache's own allowance and returned from memory
    /// afterwards, with no object acquired. An evicted answer costs the
    /// same reads again and nothing else; a failed read remembers nothing.
    pub(crate) fn portable(
        &self,
        root: InodeMetadata,
        kind: InodeKind,
    ) -> ContentResult<PortableMetadata> {
        let Some(root) = root.root() else {
            return read_portable(self, root, kind, &mut AttributeReadWork::default());
        };
        if let Some(remembered) = self.state()?.cache.portable(root, kind) {
            return Ok(remembered);
        }
        let metadata = read_portable(
            self,
            InodeMetadata::Root(root),
            kind,
            &mut AttributeReadWork::default(),
        )?;
        let mut state = self.state()?;
        let evictions = state.cache.remember_portable(root, kind, metadata);
        state.work.evictions = state.work.evictions.saturating_add(evictions);
        state.work.portable_metadata_reads = state.work.portable_metadata_reads.saturating_add(1);
        Ok(metadata)
    }
    /// Whether this client is memory-only or already caches `id`.
    pub(crate) fn caches_object(&self, id: ObjectId) -> bool {
        self.resident
            || self
                .state()
                .is_ok_and(|state| state.cache.within(id, usize::MAX))
    }
}
impl AuthenticatedObjects for CanonicalClient {
    fn cached_canonical_batch(
        &self,
        ids: &[ObjectId],
        bytes: usize,
    ) -> ContentResult<Vec<Option<Vec<u8>>>> {
        Ok(self
            .cached(ids, bytes)?
            .into_iter()
            .map(|value| value.map(owned))
            .collect())
    }

    fn cached_canonical_shared_batch(
        &self,
        ids: &[ObjectId],
        bytes: usize,
    ) -> ContentResult<Vec<Option<Arc<Vec<u8>>>>> {
        self.cached(ids, bytes)
    }

    fn decoded_pages(
        &self,
    ) -> Option<&layerfs_content::filesystem::tree::pages::decoded::DecodedPages> {
        Some(&self.cache.decoded)
    }
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        Ok(self
            .read_canonical_shared_batch(ids)?
            .into_iter()
            .map(owned)
            .collect())
    }
    fn read_canonical_shared_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Arc<Vec<u8>>>> {
        self.demand(ids, DEMAND_BYTES, |misses, _| {
            self.source.read_verified_batch(misses)
        })
    }

    fn read_canonical_shared_batch_scoped(
        &self,
        ids: &[ObjectId],
        _scope: layerfs_telemetry::timer::TimingScope<'_>,
    ) -> ContentResult<Vec<Arc<Vec<u8>>>> {
        self.read_canonical_shared_batch(ids)
    }

    /// Cached objects' lengths without a copy; the misses asked of the
    /// provider in one lookup (#272). A memory-only client has no answer.
    fn canonical_lengths(&self, ids: &[ObjectId]) -> ContentResult<Option<Vec<usize>>> {
        if self.resident {
            return Ok(None);
        }
        if ids.len() > DEMAND_IDS {
            return Err(ContentError::BoundedCapacityExceeded {
                what: "base demand ids",
                limit: DEMAND_IDS as u64,
                actual: ids.len() as u64,
            });
        }
        let known = {
            let state = self.state()?;
            ids.iter()
                .map(|id| state.cache.canonical_len(*id))
                .collect()
        };
        layerfs_content::object::lengths_known_or_asked(ids, known, |misses| {
            self.source.canonical_lengths(misses)
        })
    }

    /// [`Self::read_canonical_batch`] within `bytes`: the misses are
    /// demanded within what the hits left of it.
    fn read_canonical_batch_within(
        &self,
        ids: &[ObjectId],
        bytes: usize,
        scope: layerfs_telemetry::timer::TimingScope<'_>,
    ) -> ContentResult<Vec<Vec<u8>>> {
        Ok(self
            .read_canonical_shared_batch_within(ids, bytes, scope)?
            .into_iter()
            .map(owned)
            .collect())
    }

    fn read_canonical_shared_batch_within(
        &self,
        ids: &[ObjectId],
        bytes: usize,
        scope: layerfs_telemetry::timer::TimingScope<'_>,
    ) -> ContentResult<Vec<Arc<Vec<u8>>>> {
        let limit = bytes.min(DEMAND_BYTES);
        self.demand(ids, limit, |misses, left| {
            self.source.read_verified_batch_within(misses, left, scope)
        })
    }

    fn batches_read_ahead(&self) -> bool {
        !self.resident && (self.sibling_reads.is_some() || self.source.reads_each_at_once())
    }

    fn read_canonical_shared_ahead(
        &self,
        demanded: ObjectId,
        ahead: &[ObjectId],
    ) -> ContentResult<AheadBatch> {
        self.demand_ahead(demanded, ahead)
    }
}

/// Thin reader over [`CanonicalClient`] for chunked stream reads: when
/// `promote` is `false` (continuing a mounted sequential stream), probation
/// hits stay in probation rather than promoting boundary-straddling chunks into
/// the normal LRU.
pub(crate) struct StreamReader<'a> {
    client: &'a CanonicalClient,
    promote: bool,
}

impl AuthenticatedObjects for StreamReader<'_> {
    fn cached_canonical_shared_batch(
        &self,
        ids: &[ObjectId],
        bytes: usize,
    ) -> ContentResult<Vec<Option<Arc<Vec<u8>>>>> {
        self.client.cached_with_promotion(ids, bytes, self.promote)
    }

    fn decoded_pages(
        &self,
    ) -> Option<&layerfs_content::filesystem::tree::pages::decoded::DecodedPages> {
        self.client.decoded_pages()
    }

    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        Ok(self
            .read_canonical_shared_batch(ids)?
            .into_iter()
            .map(owned)
            .collect())
    }

    fn read_canonical_shared_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Arc<Vec<u8>>>> {
        self.client
            .demand_with_promotion(ids, DEMAND_BYTES, self.promote, |misses, _| {
                self.client.source.read_verified_batch(misses)
            })
    }

    fn read_canonical_shared_batch_scoped(
        &self,
        ids: &[ObjectId],
        _scope: layerfs_telemetry::timer::TimingScope<'_>,
    ) -> ContentResult<Vec<Arc<Vec<u8>>>> {
        self.read_canonical_shared_batch(ids)
    }

    fn canonical_lengths(&self, ids: &[ObjectId]) -> ContentResult<Option<Vec<usize>>> {
        self.client.canonical_lengths(ids)
    }

    fn read_canonical_batch_within(
        &self,
        ids: &[ObjectId],
        bytes: usize,
        scope: layerfs_telemetry::timer::TimingScope<'_>,
    ) -> ContentResult<Vec<Vec<u8>>> {
        Ok(self
            .read_canonical_shared_batch_within(ids, bytes, scope)?
            .into_iter()
            .map(owned)
            .collect())
    }

    fn read_canonical_shared_batch_within(
        &self,
        ids: &[ObjectId],
        bytes: usize,
        scope: layerfs_telemetry::timer::TimingScope<'_>,
    ) -> ContentResult<Vec<Arc<Vec<u8>>>> {
        let limit = bytes.min(DEMAND_BYTES);
        self.client
            .demand_with_promotion(ids, limit, self.promote, |misses, left| {
                self.client
                    .source
                    .read_verified_batch_within(misses, left, scope)
            })
    }

    fn batches_read_ahead(&self) -> bool {
        self.client.batches_read_ahead()
    }

    fn read_canonical_shared_ahead(
        &self,
        demanded: ObjectId,
        ahead: &[ObjectId],
    ) -> ContentResult<AheadBatch> {
        self.client.read_canonical_shared_ahead(demanded, ahead)
    }
}

impl CanonicalClient {
    pub(crate) fn stream_reader(&self, promote: bool) -> StreamReader<'_> {
        StreamReader {
            client: self,
            promote,
        }
    }

    fn cached(&self, ids: &[ObjectId], bytes: usize) -> ContentResult<Vec<Option<Arc<Vec<u8>>>>> {
        self.cached_with_promotion(ids, bytes, true)
    }

    fn cached_with_promotion(
        &self,
        ids: &[ObjectId],
        bytes: usize,
        promote: bool,
    ) -> ContentResult<Vec<Option<Arc<Vec<u8>>>>> {
        let mut state = self.state()?;
        let mut remaining = bytes;
        let mut values = Vec::with_capacity(ids.len());
        for id in ids {
            if !state.cache.within(*id, remaining) {
                values.push(None);
                continue;
            }
            let value = state.cache.get_with_promotion(*id, remaining, promote)?;
            if let Some(value) = &value {
                remaining -= value.len();
                state.work.cache_hits = state.work.cache_hits.saturating_add(1);
            }
            values.push(value);
        }
        Ok(values)
    }

    /// One demand: hits from the cache, misses from `upstream` in one
    /// batch, the whole within `limit` canonical bytes; `upstream` is given
    /// what the hits left of it. A miss is hashed where `upstream` read it
    /// and only compared with the identity demanded for it here. A hit is
    /// the cached body itself, shared and not copied (#393).
    fn demand(
        &self,
        ids: &[ObjectId],
        limit: usize,
        upstream: impl FnOnce(&[ObjectId], usize) -> ContentResult<Vec<VerifiedObject>>,
    ) -> ContentResult<Vec<Arc<Vec<u8>>>> {
        self.demand_with_promotion(ids, limit, true, upstream)
    }

    fn demand_with_promotion(
        &self,
        ids: &[ObjectId],
        limit: usize,
        promote: bool,
        upstream: impl FnOnce(&[ObjectId], usize) -> ContentResult<Vec<VerifiedObject>>,
    ) -> ContentResult<Vec<Arc<Vec<u8>>>> {
        if ids.len() > DEMAND_IDS {
            return Err(ContentError::BoundedCapacityExceeded {
                what: "base demand ids",
                limit: DEMAND_IDS as u64,
                actual: ids.len() as u64,
            });
        }
        let mut values = vec![None; ids.len()];
        let mut misses = Vec::new();
        let mut cached_bytes = 0;
        {
            let mut state = self
                .cache
                .state
                .lock()
                .map_err(|_| ContentError::ProviderFailure {
                    what: "base cache owner",
                })?;
            for (index, id) in ids.iter().enumerate() {
                if self.resident && !state.cache.within(*id, RESIDENT_BYTES) {
                    return Err(NOT_RESIDENT);
                }
                if let Some(value) = state.cache.get_with_promotion(
                    *id,
                    limit.saturating_sub(cached_bytes),
                    promote,
                )? {
                    cached_bytes += value.len();
                    values[index] = Some(value);
                    state.work.cache_hits = state.work.cache_hits.saturating_add(1);
                } else {
                    misses.push((index, *id));
                    state.work.cache_misses = state.work.cache_misses.saturating_add(1);
                    if state.cache.take_evicted_normal(*id) {
                        state.work.metadata_redemands =
                            state.work.metadata_redemands.saturating_add(1);
                    }
                }
            }
            if !misses.is_empty() {
                state.work.upstream_batches = state.work.upstream_batches.saturating_add(1);
            }
        }
        // No cache lock spans transport, provider service or authentication.
        let mut fallbacks = 0_u64;
        if !misses.is_empty() {
            let demand: Vec<_> = misses.iter().map(|(_, id)| *id).collect();
            let fallbacks_before = layerfs_content::object::default_verified_fallbacks();
            let fetched = upstream(&demand, limit.saturating_sub(cached_bytes))?;
            fallbacks = layerfs_content::object::default_verified_fallbacks()
                .saturating_sub(fallbacks_before);
            if fetched.len() != misses.len() {
                return Err(ContentError::BatchCardinality {
                    requested: misses.len(),
                    returned: fetched.len(),
                });
            }
            for ((index, id), object) in misses.iter().zip(fetched) {
                check_verified(*id, &object)?;
                values[*index] = Some(Arc::new(object.into_bytes()));
            }
        }
        let mut result = Vec::with_capacity(ids.len());
        let mut bytes = 0_usize;
        for value in values {
            let value = value.ok_or(ContentError::BatchCardinality {
                requested: ids.len(),
                returned: result.len(),
            })?;
            bytes = bytes
                .checked_add(value.len())
                .ok_or(ContentError::LengthOverflow)?;
            if bytes > limit {
                return Err(ContentError::BoundedCapacityExceeded {
                    what: "base demand bytes",
                    limit: limit as u64,
                    actual: bytes as u64,
                });
            }
            result.push(value);
        }
        let mut state = self
            .cache
            .state
            .lock()
            .map_err(|_| ContentError::ProviderFailure {
                what: "base cache owner",
            })?;
        let mut observed = Acquired::default();
        for (index, id) in misses {
            let evictions = state.cache.insert(id, Arc::clone(&result[index]));
            state.work.evictions = state.work.evictions.saturating_add(evictions);
            observed.add(&result[index]);
        }
        observed.default_verified_fallbacks = fallbacks;
        observed.record(&mut state.work);
        Ok(result)
    }

    /// Reads `demanded` and warms missing `ahead` objects in one per-object
    /// demand when `demanded` misses the cache; `ahead` failures stay isolated.
    fn demand_ahead(&self, demanded: ObjectId, ahead: &[ObjectId]) -> ContentResult<AheadBatch> {
        if ahead.is_empty() || !self.batches_read_ahead() {
            return Ok((
                self.read_canonical_shared(demanded)?,
                (0..ahead.len()).map(|_| None).collect(),
            ));
        }
        let total = 1 + ahead.len();
        if total > DEMAND_IDS {
            return Err(ContentError::BoundedCapacityExceeded {
                what: "base demand ids",
                limit: DEMAND_IDS as u64,
                actual: total as u64,
            });
        }
        let mut results: Vec<Option<AheadResult<Arc<Vec<u8>>>>> =
            (0..ahead.len()).map(|_| None).collect();
        let mut misses: Vec<(Option<usize>, ObjectId)> = Vec::with_capacity(total);
        let mut cached_bytes = 0_usize;
        {
            let mut state = self.state()?;
            if let Some(value) = state.cache.get(demanded, DEMAND_BYTES)? {
                state.work.cache_hits = state.work.cache_hits.saturating_add(1);
                return Ok((value, results));
            }
            misses.push((None, demanded));
            state.work.cache_misses = state.work.cache_misses.saturating_add(1);
            if state.cache.take_evicted_normal(demanded) {
                state.work.metadata_redemands = state.work.metadata_redemands.saturating_add(1);
            }
            for (index, &id) in ahead.iter().enumerate() {
                let remaining = DEMAND_BYTES.saturating_sub(cached_bytes);
                if state.cache.within(id, remaining) {
                    if let Some(value) = state.cache.get(id, remaining)? {
                        cached_bytes += value.len();
                        results[index] = Some(Ok(value));
                        state.work.cache_hits = state.work.cache_hits.saturating_add(1);
                        continue;
                    }
                }
                misses.push((Some(index), id));
                state.work.cache_misses = state.work.cache_misses.saturating_add(1);
                if state.cache.take_evicted_normal(id) {
                    state.work.metadata_redemands = state.work.metadata_redemands.saturating_add(1);
                }
            }
            state.work.upstream_batches = state.work.upstream_batches.saturating_add(1);
        }
        let demand: Vec<ObjectId> = misses.iter().map(|(_, id)| *id).collect();
        let fallbacks_before = layerfs_content::object::default_verified_fallbacks();
        let fetched = match &self.sibling_reads {
            Some(reads) => reads.read_ahead_verified(&demand)?,
            None => self
                .source
                .read_verified_each(&demand)?
                .into_iter()
                .map(|r| r.map_err(deferred))
                .collect(),
        };
        let fallbacks =
            layerfs_content::object::default_verified_fallbacks().saturating_sub(fallbacks_before);
        if fetched.len() != demand.len() {
            return Err(ContentError::BatchCardinality {
                requested: demand.len(),
                returned: fetched.len(),
            });
        }
        let mut items = misses.into_iter().zip(fetched);
        let (_, first_result) = items.next().ok_or(ContentError::MissingObject)?;
        let first_verified = first_result.map_err(|raise| raise())?;
        check_verified(demanded, &first_verified)?;
        let first_bytes = Arc::new(first_verified.into_bytes());
        if first_bytes.len() > DEMAND_BYTES {
            return Err(ContentError::BoundedCapacityExceeded {
                what: "base demand bytes",
                limit: DEMAND_BYTES as u64,
                actual: first_bytes.len() as u64,
            });
        }
        let mut bytes = cached_bytes.saturating_add(first_bytes.len());
        let mut insert_ahead: Vec<(ObjectId, Arc<Vec<u8>>)> = Vec::new();
        for ((slot, id), result) in items {
            let Some(index) = slot else {
                continue;
            };
            let checked = result.and_then(|object| {
                check_verified(id, &object).map_err(deferred)?;
                Ok(Arc::new(object.into_bytes()))
            });
            match checked {
                Ok(body) => {
                    if let Some(next_bytes) = bytes.checked_add(body.len()) {
                        if next_bytes <= DEMAND_BYTES {
                            bytes = next_bytes;
                            insert_ahead.push((id, Arc::clone(&body)));
                            results[index] = Some(Ok(body));
                        }
                    }
                }
                Err(error) => results[index] = Some(Err(error)),
            }
        }
        let mut state = self.state()?;
        let mut observed = Acquired::default();
        let evictions = state.cache.insert(demanded, Arc::clone(&first_bytes));
        state.work.evictions = state.work.evictions.saturating_add(evictions);
        observed.add(&first_bytes);
        for (id, body) in insert_ahead {
            let evictions = state.cache.insert(id, Arc::clone(&body));
            state.work.evictions = state.work.evictions.saturating_add(evictions);
            observed.add(&body);
        }
        observed.default_verified_fallbacks = fallbacks;
        observed.record(&mut state.work);
        Ok((first_bytes, results))
    }
}

pub(super) fn is_canonical_metadata(bytes: &[u8]) -> bool {
    let Ok(value) = layerfs_content::object::codec::decode_bytes_object(bytes) else {
        return false;
    };
    !value.starts_with(CHUNK_MAGIC)
        && layerfs_content::whole_file_payload(bytes).is_ok_and(|payload| payload.is_none())
}

#[derive(Default)]
pub(super) struct Acquired {
    authenticated_bytes: u64,
    whole_file_bytes: u64,
    metadata: bool,
    pub(super) default_verified_fallbacks: u64,
}
impl Acquired {
    pub(super) fn add(&mut self, bytes: &[u8]) {
        self.authenticated_bytes += bytes.len() as u64;
        if layerfs_content::whole_file_payload(bytes).is_ok_and(|payload| payload.is_some()) {
            self.whole_file_bytes += bytes.len() as u64;
        } else {
            self.metadata |= is_canonical_metadata(bytes);
        }
    }
    pub(super) fn record(self, work: &mut ClientWork) {
        work.authenticated_bytes = work
            .authenticated_bytes
            .saturating_add(self.authenticated_bytes);
        work.payload_batches = work
            .payload_batches
            .saturating_add(u64::from(self.whole_file_bytes > 0));
        work.payload_bytes = work.payload_bytes.saturating_add(self.whole_file_bytes);
        work.metadata_batches = work
            .metadata_batches
            .saturating_add(u64::from(self.metadata));
        work.default_verified_fallbacks = work
            .default_verified_fallbacks
            .saturating_add(self.default_verified_fallbacks);
    }
}
