//! Authenticated canonical acquisition and exact immutable cache keys.
use crate::base::streams::{Binding, Sibling, SIBLING_BUDGET_DIVISOR, SIBLING_PREFETCH_MIN_CACHE};
pub(super) use crate::cache::CANONICAL_BYTES;
use crate::cache::{check_verified, owned, CanonicalCache};
use layerfs_content::file::cdc::MAXIMUM_CHUNK_BYTES;
use layerfs_content::file::mapping::{
    chunk_canonical_len, decode_node_with_context, ExtentNode, FileState, CHUNK_MAGIC,
    READ_NAVIGATION_WAVE,
};
use layerfs_content::filesystem::tree::attribute::{
    read_portable, AttributeReadWork, PortableMetadata,
};
use layerfs_content::object::inode_leaf::{InodeKind, InodeMetadata};
use layerfs_content::{
    AuthenticatedObjects, ContentError, ContentResult, ObjectId, SharedSlice, VerifiedObject,
};
use std::ops::Range;
use std::sync::Arc;

pub(super) const DEMAND_IDS: usize = 4096;
pub(super) const DEMAND_BYTES: usize = 32 * 1024 * 1024;

/// Largest object a memory-only read answers. Such a read runs inside an owner
/// job; a larger object is left to the ordinary demand outside it.
const RESIDENT_BYTES: usize = 64 * 1024;

/// Bytes a sequential base read fetches past its window (layerfs-project
/// #97, owner-approved 2026-11-06), so the following windows find their
/// objects in the cache. The chunks a window lacks are demanded in one
/// upstream batch, not one read wave at a time.
const READ_AHEAD: u64 = 8 * 1024 * 1024;
/// Smallest cache allowance that reads ahead: two windows, the one being
/// read and the one fetched ahead, so a fetch never evicts the window it
/// fetched. Read-ahead fetches only when the reader has passed the previous
/// window, so it never holds more than these two windows per reader (owner
/// cap: 16 MiB); an allowance follows at most one stream per two windows.
const READ_AHEAD_CACHE: usize = 2 * READ_AHEAD as usize;
/// Most chunks one read-ahead demand names: within [`DEMAND_IDS`] and, at
/// the largest chunk, within [`DEMAND_BYTES`]. When a window lacks more
/// chunks than this, it is fetched up to this many and its stream records
/// where that stopped, so the read that passes that point reads ahead again
/// (layerfs-project#272 P4a, owner sign-off 2026-12-04).
const AHEAD_IDS: usize = {
    let by_bytes = DEMAND_BYTES / chunk_canonical_len(MAXIMUM_CHUNK_BYTES);
    if by_bytes < DEMAND_IDS {
        by_bytes
    } else {
        DEMAND_IDS
    }
};
/// Mapping pages one level of a read-ahead walk demands at most; the window
/// is cut at the first page past them.
const AHEAD_PAGES: usize = READ_NAVIGATION_WAVE;

/// One mapping page a read-ahead walk reaches: its identity, whether it is
/// the root, where it starts and the summary its parent recorded.
struct Page {
    id: ObjectId,
    root: bool,
    base: u64,
    bytes: u64,
    extents: u64,
    level: u8,
}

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

/// A runtime-backed authenticated object provider with bounded immutable caching.
/// Upstream implements its public demand-window/authority contract; allocation
/// before upstream returns remains that provider's responsibility.
pub struct CanonicalClient {
    source: Arc<dyn AuthenticatedObjects + Send + Sync>,
    sibling_reads: Option<Arc<dyn SiblingReads>>,
    pub(super) cache: Arc<CanonicalCache>,
    pub(super) lengths: Option<Arc<dyn crate::FileLengths + Send + Sync>>,
    /// Answers only from the cache: no upstream demand is ever made.
    pub(super) resident: bool,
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
        }
    }
    /// Supplies the admitted operation's grouped read port.
    pub fn with_sibling_reads(mut self, reads: Arc<dyn SiblingReads>) -> Self {
        self.sibling_reads = Some(reads);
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
    ) -> ContentResult<Option<Arc<Vec<u8>>>> {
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
        let canonical = Arc::new(canonical.into_bytes());
        observed.add(&canonical);
        if whole {
            retain_probation(&mut state, root, Arc::clone(&canonical), true);
        } else {
            let evictions = state.cache.insert(root, Arc::clone(&canonical));
            state.work.evictions = state.work.evictions.saturating_add(evictions);
        }
        for (id, value) in siblings {
            observed.add(value.as_bytes());
            retain_probation(&mut state, id, Arc::new(value.into_bytes()), false);
        }
        observed.default_verified_fallbacks = fallbacks;
        observed.record(&mut state.work);
        Ok(Some(canonical))
    }

    /// Bounded cumulative acquisition counters and logical cache charge.
    pub fn diagnostics(&self) -> ContentResult<ClientWork> {
        self.cache.diagnostics()
    }
    /// What a base read of `start..end` of chunked content `root` (of
    /// `length` bytes) should fetch ahead, if anything. A read that continues
    /// a followed stream ([`Streams`]) and passes what it already fetched
    /// fetches the rest of its own range and up to [`READ_AHEAD`] bytes past
    /// it ([`Self::read_ahead`]), so the windows after it are served from the
    /// cache; any other read fetches nothing ahead and starts a stream. What
    /// is fetched ahead is cached like any other object, within the allowance.
    pub(crate) fn read_through(
        &self,
        root: ObjectId,
        start: u64,
        end: u64,
        length: u64,
    ) -> Option<Range<u64>> {
        if self.resident {
            return None;
        }
        let mut state = self.state().ok()?;
        let capacity = state.cache.capacity();
        if capacity < READ_AHEAD_CACHE {
            return None;
        }
        let until = state
            .streams
            .follow(root, start, end, capacity / READ_AHEAD_CACHE)?;
        if end <= until {
            return None;
        }
        let through = end.saturating_add(READ_AHEAD).min(length).max(end);
        state.streams.fetched(through);
        // At most one window of the read itself: a larger read fetches the
        // rest of its own range on demand.
        Some(until.max(start).max(end.saturating_sub(READ_AHEAD))..through)
    }
    /// Places the chunks of `range` of chunked content `state` that the
    /// cache lacks in the cache, demanded in one upstream batch, and returns
    /// where that stopped: `range.end`, or the first page or chunk past the
    /// cuts. The mapping pages on the way are demanded a level at a time, at
    /// most [`AHEAD_PAGES`] per level, and at most [`AHEAD_IDS`] chunks the
    /// cache lacks are fetched, each named once. Nothing is written anywhere
    /// and no fetched byte is held past the call except in the cache. A
    /// failure fails the read that asked for it.
    pub(crate) fn read_ahead(&self, state: FileState, range: Range<u64>) -> ContentResult<u64> {
        let mut level = vec![Page {
            id: state.mapping_root,
            root: true,
            base: 0,
            bytes: state.logical_len,
            extents: state.extent_count,
            level: state.tree_level,
        }];
        let mut end = range.end;
        let mut reached = Vec::new();
        while !level.is_empty() {
            let mut pages = Vec::with_capacity(level.len().min(AHEAD_PAGES));
            for page in level {
                let page_end = page
                    .base
                    .checked_add(page.bytes)
                    .ok_or(ContentError::LengthOverflow)?;
                if page_end <= range.start || page.base >= end {
                    continue;
                }
                if pages.len() == AHEAD_PAGES {
                    end = page.base;
                    break;
                }
                pages.push(page);
            }
            let ids: Vec<ObjectId> = pages.iter().map(|page| page.id).collect();
            let values = self.read_canonical_shared_batch(&ids)?;
            level = Vec::new();
            for (page, value) in pages.iter().zip(values) {
                let node = decode_node_with_context(&value, page.root)?;
                if node.level() != page.level
                    || node.logical_len() != page.bytes
                    || node.extent_count() != page.extents
                {
                    return Err(ContentError::InvalidRecord("mapping page summary"));
                }
                match node {
                    ExtentNode::Leaf { extents, .. } => {
                        let mut at = page.base;
                        for extent in extents {
                            let next = at
                                .checked_add(u64::from(extent.logical_length()))
                                .ok_or(ContentError::LengthOverflow)?;
                            if at < end && next > range.start {
                                reached.push((at, extent.payload_object_id()));
                            }
                            at = next;
                        }
                    }
                    ExtentNode::Branch { children, .. } => {
                        let child_level = page
                            .level
                            .checked_sub(1)
                            .ok_or(ContentError::MappingDepthExceeded)?;
                        let (mut bytes, mut extents) = (0_u64, 0_u64);
                        for child in children {
                            level.push(Page {
                                id: child.child_object_id,
                                root: false,
                                base: page
                                    .base
                                    .checked_add(bytes)
                                    .ok_or(ContentError::LengthOverflow)?,
                                bytes: child
                                    .cumulative_logical_end
                                    .checked_sub(bytes)
                                    .ok_or(ContentError::InvalidRecord("mapping branch order"))?,
                                extents: child
                                    .cumulative_extent_end
                                    .checked_sub(extents)
                                    .ok_or(ContentError::InvalidRecord("mapping branch order"))?,
                                level: child_level,
                            });
                            bytes = child.cumulative_logical_end;
                            extents = child.cumulative_extent_end;
                        }
                    }
                }
            }
        }
        let mut chunks = Vec::new();
        {
            let (cached, mut seen) = (self.state()?, std::collections::BTreeSet::new());
            for (at, id) in reached {
                if cached.cache.within(id, usize::MAX) || !seen.insert(id) {
                    continue;
                }
                if chunks.len() == AHEAD_IDS {
                    end = at;
                    break;
                }
                chunks.push(id);
            }
        }
        self.fetch_ahead(&chunks)?;
        Ok(end)
    }
    /// After a successful [`Self::read_ahead`] planned up to `planned` for
    /// the read of `root` that ended at `read`: its stream has fetched only
    /// up to `stop`, so the read that passes `stop` reads ahead again. A
    /// failed read-ahead leaves the stream as [`Self::read_through`]
    /// recorded it: nothing is retried.
    pub(crate) fn read_ahead_stopped(&self, root: ObjectId, planned: u64, read: u64, stop: u64) {
        if let Ok(mut state) = self.state() {
            state.streams.stopped(root, planned, read, stop);
        }
    }
    /// Demands the `ids` the cache lacks in one upstream batch and caches
    /// them, each checked against the identity demanded for it, as any
    /// demanded object is; a failed batch caches none.
    pub(super) fn fetch_ahead(&self, ids: &[ObjectId]) -> ContentResult<()> {
        let wanted: Vec<ObjectId> = {
            let mut state = self.state()?;
            let wanted: Vec<ObjectId> = ids
                .iter()
                .copied()
                .filter(|id| !state.cache.within(*id, usize::MAX))
                .collect();
            if !wanted.is_empty() {
                state.work.cache_misses =
                    state.work.cache_misses.saturating_add(wanted.len() as u64);
                state.work.upstream_batches = state.work.upstream_batches.saturating_add(1);
            }
            wanted
        };
        if wanted.is_empty() {
            return Ok(());
        }
        // No cache lock spans transport, provider service or authentication.
        let fallbacks_before = layerfs_content::object::default_verified_fallbacks();
        let fetched = self.source.read_verified_batch(&wanted)?;
        let fallbacks =
            layerfs_content::object::default_verified_fallbacks().saturating_sub(fallbacks_before);
        if fetched.len() != wanted.len() {
            return Err(ContentError::BatchCardinality {
                requested: wanted.len(),
                returned: fetched.len(),
            });
        }
        let mut bytes = 0_usize;
        for (id, value) in wanted.iter().zip(&fetched) {
            check_verified(*id, value)?;
            bytes = bytes
                .checked_add(value.len())
                .ok_or(ContentError::LengthOverflow)?;
            if bytes > DEMAND_BYTES {
                return Err(ContentError::BoundedCapacityExceeded {
                    what: "base read-ahead bytes",
                    limit: DEMAND_BYTES as u64,
                    actual: bytes as u64,
                });
            }
        }
        let mut state = self.state()?;
        let mut observed = Acquired::default();
        for (id, value) in wanted.into_iter().zip(fetched) {
            let body = Arc::new(value.into_bytes());
            let evictions = state.cache.insert(id, Arc::clone(&body));
            state.work.evictions = state.work.evictions.saturating_add(evictions);
            observed.add(&body);
        }
        observed.default_verified_fallbacks = fallbacks;
        observed.record(&mut state.work);
        Ok(())
    }
    /// Whether this client answers from memory only.
    pub(crate) const fn is_resident(&self) -> bool {
        self.resident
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
}

impl CanonicalClient {
    fn cached(&self, ids: &[ObjectId], bytes: usize) -> ContentResult<Vec<Option<Arc<Vec<u8>>>>> {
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
}

fn retain_probation(
    state: &mut crate::cache::State,
    id: ObjectId,
    value: Arc<Vec<u8>>,
    used: bool,
) {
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
struct Acquired {
    authenticated_bytes: u64,
    whole_file_bytes: u64,
    metadata: bool,
    default_verified_fallbacks: u64,
}
impl Acquired {
    fn add(&mut self, bytes: &[u8]) {
        self.authenticated_bytes += bytes.len() as u64;
        if layerfs_content::whole_file_payload(bytes).is_ok_and(|payload| payload.is_some()) {
            self.whole_file_bytes += bytes.len() as u64;
        } else {
            self.metadata |= is_canonical_metadata(bytes);
        }
    }
    fn record(self, work: &mut ClientWork) {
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
