//! Authenticated canonical acquisition and exact immutable cache keys.
use crate::base::streams::{Binding, Sibling, SIBLING_BUDGET_DIVISOR, SIBLING_PREFETCH_MIN_CACHE};
use crate::cache::CanonicalCache;
use layerfs_content::file::mapping::CHUNK_MAGIC;
use layerfs_content::filesystem::tree::attribute::{
    read_portable, AttributeReadWork, PortableMetadata,
};
use layerfs_content::object::inode_leaf::{InodeKind, InodeMetadata};
use layerfs_content::{
    AuthenticatedObjects, ContentError, ContentResult, ObjectId, VerifiedObject,
};
use std::sync::Arc;

pub(super) const DEMAND_IDS: usize = 4096;
pub(super) const DEMAND_BYTES: usize = 32 * 1024 * 1024;
pub(super) const CANONICAL_BYTES: usize = 16 * 1024 * 1024;
/// Largest object a memory-only read copies. Such a read runs inside an owner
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
    /// Base directories whose child-directory count was derived by listing.
    pub directory_count_scans: u64,
    /// Child-directory counts currently remembered; at most
    /// [`crate::DIRECTORY_COUNT_CAPACITY`].
    pub directory_counts: usize,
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
    /// Read-aheads started in the background, behind the read that planned
    /// them (#413).
    pub background_read_aheads: u64,
    /// Read-aheads fetched under custody of their own inside the read that
    /// continues a stream, with a fresh source (#413): its first, and one
    /// whenever no fetch behind the reads can run.
    pub inline_read_aheads: u64,
    /// Those of `background_read_aheads` and `inline_read_aheads` that
    /// failed. Each was one attempt: its failure is no read's, and nothing
    /// is retried.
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
    /// Where a background read-ahead gets its source; none reads ahead
    /// inside the read that plans it.
    pub(super) fresh: Option<FreshSource>,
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
    /// Lets a sequential read fetch its stream's next window in the
    /// background, through a source `fresh` makes for each fetch (#413).
    pub fn with_fresh_source(mut self, fresh: FreshSource) -> Self {
        self.fresh = Some(fresh);
        self
    }

    /// The length provider's own answer, asked every time: nothing is
    /// remembered and nothing remembered is used. Commit construction checks
    /// a captured file against it.
    pub(crate) fn provided_length(&self, id: ObjectId) -> crate::WorkspaceResult<u64> {
        self.lengths
            .as_ref()
            .ok_or(crate::WorkspaceError::MissingLengthProvider)?
            .file_length(id)
    }
    /// Whether the length of `id` is remembered, without a demand.
    pub(crate) fn remembers_length(&self, id: ObjectId) -> bool {
        self.state()
            .is_ok_and(|mut state| state.cache.length(id).is_some())
    }
    /// Batches missing lengths and remembers singly linked base bindings.
    pub(crate) fn provide_lengths_in_directory(
        &self,
        dir: Binding,
        ids: &[ObjectId],
        siblings: &[Sibling<'_>],
    ) -> crate::WorkspaceResult<()> {
        let Some(provider) = self.lengths.as_ref().filter(|_| !self.resident) else {
            return Ok(());
        };
        let wanted: Vec<ObjectId> = {
            let mut state = self.state()?;
            let mut wanted: Vec<ObjectId> = ids
                .iter()
                .copied()
                .filter(|id| state.cache.length(*id).is_none())
                .collect();
            wanted.sort_unstable();
            wanted.dedup();
            wanted
        };
        if !wanted.is_empty() {
            let values = provider.file_lengths(&wanted)?;
            if values.len() != wanted.len() {
                return Err(ContentError::BatchCardinality {
                    requested: wanted.len(),
                    returned: values.len(),
                }
                .into());
            }
            let mut state = self.state()?;
            for (id, length) in wanted.into_iter().zip(values) {
                let evictions = state.cache.remember_length(id, length).unwrap_or(0);
                state.work.evictions = state.work.evictions.saturating_add(evictions);
            }
        }
        let mut state = self.state()?;
        let cap = state.cache.capacity();
        if cap >= SIBLING_PREFETCH_MIN_CACHE {
            let window: Vec<_> = siblings
                .iter()
                .filter_map(|entry| {
                    let length = state.cache.length(entry.root)?;
                    Some((Arc::from(entry.name), entry.serial, entry.root, length))
                })
                .collect();
            let charged = state.streams.remember_directory_siblings(
                dir,
                window,
                cap / SIBLING_BUDGET_DIVISOR,
            );
            let evictions = state.cache.set_sibling_bytes(charged);
            state.work.evictions = state.work.evictions.saturating_add(evictions);
        }
        Ok(())
    }

    /// When a sequential sibling batch owns the requested root, its exact
    /// result belongs to the read. Only successful siblings enter probation.
    pub(crate) fn sibling_file_root(
        &self,
        binding: Binding,
        root: ObjectId,
    ) -> ContentResult<Option<Vec<u8>>> {
        if self.resident || (self.sibling_reads.is_none() && !self.source.reads_each_at_once()) {
            return Ok(None);
        }
        let batch = {
            let mut state = self.state()?;
            if state.cache.capacity() < SIBLING_PREFETCH_MIN_CACHE {
                return Ok(None);
            }
            if state.cache.within(root, usize::MAX) {
                state.streams.note_small_file_read(binding);
                return Ok(None);
            }
            let state = &mut *state;
            let cache = &state.cache;
            let ids =
                state
                    .streams
                    .plan_sibling_batch(binding, cache.probation_limit() as u64, |id| {
                        cache.within(id, usize::MAX)
                    });
            if ids.len() < 2 || ids[0] != root {
                return Ok(None);
            }
            state.work.cache_misses = state.work.cache_misses.saturating_add(ids.len() as u64);
            state.work.upstream_batches = state.work.upstream_batches.saturating_add(1);
            ids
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
        observed.add(canonical.as_bytes());
        if whole {
            retain_probation(&mut state, root, canonical.as_bytes(), true);
        } else {
            let evictions = state.cache.insert(root, canonical.as_bytes());
            state.work.evictions = state.work.evictions.saturating_add(evictions);
        }
        for (id, value) in siblings {
            observed.add(value.as_bytes());
            retain_probation(&mut state, id, value.as_bytes(), false);
        }
        observed.default_verified_fallbacks = fallbacks;
        observed.record(&mut state.work);
        Ok(Some(canonical.into_bytes()))
    }

    /// Bounded cumulative acquisition counters and logical cache charge.
    pub fn diagnostics(&self) -> ContentResult<ClientWork> {
        self.cache.diagnostics()
    }
    /// Whether this client answers from memory only.
    pub(crate) const fn is_resident(&self) -> bool {
        self.resident
    }
    /// Answers one bounded slice of a resident whole-file payload (`<= 64 KiB`)
    /// in a single copy without touching the Store. Counts as a demand hit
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
    ) -> ContentResult<Option<(Vec<u8>, u64)>> {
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
                let start = offset.min(total) as usize;
                let end = offset.saturating_add(u64::from(length)).min(total) as usize;
                Ok(Some((payload[start..end].to_vec(), total)))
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
    /// The remembered child-directory count of one directory content root.
    pub(crate) fn directory_count(&self, root: ObjectId) -> ContentResult<Option<u64>> {
        Ok(self.state()?.counts.get(root))
    }
    /// Remembers one count a Commit constructed, without counting a scan.
    pub(crate) fn remember_constructed_count(
        &self,
        root: ObjectId,
        count: u64,
    ) -> ContentResult<()> {
        self.state()?.counts.insert(root, count);
        Ok(())
    }
    /// Remembers one derived count; the least recently used one makes room.
    pub(crate) fn remember_directory_count(&self, root: ObjectId, count: u64) -> ContentResult<()> {
        let mut state = self.state()?;
        state.counts.insert(root, count);
        state.work.directory_count_scans = state.work.directory_count_scans.saturating_add(1);
        Ok(())
    }
}
impl AuthenticatedObjects for CanonicalClient {
    fn cached_canonical_batch(
        &self,
        ids: &[ObjectId],
        bytes: usize,
    ) -> ContentResult<Vec<Option<Vec<u8>>>> {
        let mut state = self.state()?;
        let mut remaining = bytes;
        let mut values = Vec::with_capacity(ids.len());
        for id in ids {
            if !state.cache.within(*id, remaining) {
                values.push(None);
                continue;
            }
            let value = state.cache.get(*id, remaining)?;
            if let Some(value) = &value {
                remaining -= value.len();
                state.work.cache_hits = state.work.cache_hits.saturating_add(1);
            }
            values.push(value);
        }
        Ok(values)
    }

    fn decoded_pages(
        &self,
    ) -> Option<&layerfs_content::filesystem::tree::pages::decoded::DecodedPages> {
        Some(&self.cache.decoded)
    }
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.demand(ids, DEMAND_BYTES, |misses, _| {
            self.source.read_verified_batch(misses)
        })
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
        let limit = bytes.min(DEMAND_BYTES);
        self.demand(ids, limit, |misses, left| {
            self.source.read_verified_batch_within(misses, left, scope)
        })
    }

    /// A call whose objects are all cached is lent the cache's own bytes,
    /// shared out of the cache lock instead of copied (#413), with the hits,
    /// recency and bounds a demand of them has; a call with any miss is one
    /// demand, as [`Self::read_canonical_batch`].
    fn lend_canonical_batch(
        &self,
        ids: &[ObjectId],
        bytes: Option<usize>,
        scope: layerfs_telemetry::timer::TimingScope<'_>,
        serve: &mut dyn FnMut(&[&[u8]]) -> ContentResult<()>,
    ) -> ContentResult<()> {
        let limit = bytes.map_or(DEMAND_BYTES, |bytes| bytes.min(DEMAND_BYTES));
        if let Some(lent) = self.lend_cached(ids, limit)? {
            let lent: Vec<&[u8]> = lent.iter().map(|value| value.as_slice()).collect();
            return serve(&lent);
        }
        let values = match bytes {
            Some(bytes) => self.read_canonical_batch_within(ids, bytes, scope)?,
            None => self.read_canonical_batch_scoped(ids, scope)?,
        };
        let lent: Vec<&[u8]> = values.iter().map(Vec::as_slice).collect();
        serve(&lent)
    }
}

impl CanonicalClient {
    /// Every one of `ids` from the cache, shared, as [`Self::demand`] serves
    /// a call with no miss within `limit` bytes: the same hits, recency and
    /// refusals (#413). `None` when one is not cached, or the call is one a
    /// demand refuses or a memory-only client would not answer: the caller
    /// then demands them.
    fn lend_cached(
        &self,
        ids: &[ObjectId],
        limit: usize,
    ) -> ContentResult<Option<Vec<Arc<Vec<u8>>>>> {
        if ids.len() > DEMAND_IDS {
            return Ok(None);
        }
        let mut state = self.state()?;
        let mut bytes = 0_usize;
        for id in ids {
            let Some(length) = state.cache.canonical_len(*id) else {
                return Ok(None);
            };
            if self.resident && length > RESIDENT_BYTES {
                return Ok(None);
            }
            bytes = bytes.saturating_add(length);
        }
        if bytes > limit {
            return Ok(None);
        }
        let (mut lent, mut remaining) = (Vec::with_capacity(ids.len()), limit);
        for id in ids {
            let value = state
                .cache
                .get_shared(*id, remaining)?
                .ok_or(ContentError::MissingObject)?;
            remaining -= value.len();
            state.work.cache_hits = state.work.cache_hits.saturating_add(1);
            lent.push(value);
        }
        Ok(Some(lent))
    }
    /// One demand: hits from the cache, misses from `upstream` in one
    /// batch, the whole within `limit` canonical bytes; `upstream` is given
    /// what the hits left of it. A miss is hashed where `upstream` read it
    /// and only compared with the identity demanded for it here.
    fn demand(
        &self,
        ids: &[ObjectId],
        limit: usize,
        upstream: impl FnOnce(&[ObjectId], usize) -> ContentResult<Vec<VerifiedObject>>,
    ) -> ContentResult<Vec<Vec<u8>>> {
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
                if let Some(value) = state.cache.get(*id, limit.saturating_sub(cached_bytes))? {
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
                values[*index] = Some(object.into_bytes());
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
            let evictions = state.cache.insert(id, &result[index]);
            state.work.evictions = state.work.evictions.saturating_add(evictions);
            observed.add(&result[index]);
        }
        observed.default_verified_fallbacks = fallbacks;
        observed.record(&mut state.work);
        Ok(result)
    }
}

/// A fetched object against the identity demanded for it. The object's own
/// identity is the hash of its bytes, taken once where they were read, so
/// nothing is hashed here.
pub(super) fn check_verified(id: ObjectId, object: &VerifiedObject) -> ContentResult<()> {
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

fn retain_probation(state: &mut crate::cache::State, id: ObjectId, value: &[u8], used: bool) {
    let evicted = state.cache.insert_probation(id, value, used);
    state.work.evictions = state.work.evictions.saturating_add(evicted);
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

impl crate::FileLengths for CanonicalClient {
    /// The length of one regular file's content root, for its attributes.
    /// It is a pure function of that immutable root, so an answer the
    /// provider gave once is remembered in the cache's own allowance and
    /// returned from memory afterwards, with no provider demand. A
    /// memory-only client answers nothing else. An evicted answer costs one
    /// more provider demand and nothing else.
    fn file_length(&self, id: ObjectId) -> crate::WorkspaceResult<u64> {
        if let Some(length) = self.state()?.cache.length(id) {
            return Ok(length);
        }
        let length = self.provided_length(id)?;
        let mut state = self.state()?;
        let evictions = state.cache.remember_length(id, length).unwrap_or(0);
        state.work.evictions = state.work.evictions.saturating_add(evictions);
        Ok(length)
    }
}
