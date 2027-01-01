//! Sequential read-ahead of chunked content (layerfs-project #97, #272,
//! #413). A read that continues a followed stream ([`Streams`]) has the
//! chunks ahead of it fetched into the cache, so the windows after it are
//! served from memory. A stream's first window is fetched inside the read
//! that continues it, together with that read's own range and under that
//! read's custody: its failure is that read's. With a fresh source
//! ([`CanonicalClient::with_fresh_source`]) every later window is fetched in
//! the background, behind the read that planned it, under demand custody of
//! its own; without one, inside the read that needs it. The read itself walks
//! the mapping with the walk its stream kept ([`ReadStream`]), so a stream
//! acquires and decodes each mapping page once instead of once per read. Of
//! many files read in turn only the last few keep theirs (one per
//! [`READ_AHEAD_CACHE`]); the others, like random reads, walk from the root
//! again, over the pages the cache keeps decoded (#412).
//!
//! [`Streams`]: super::streams::Streams
use super::cache::{check_verified, CanonicalCache};
use super::fetch::{Acquired, CanonicalClient, StreamReader, DEMAND_BYTES, DEMAND_IDS};
use super::fetchers::Listing;
use super::streams::{Fetching, Owner, SHORT_STEP};
use layerfs_content::file::cdc::MAXIMUM_CHUNK_BYTES;
use layerfs_content::file::mapping::{
    chunk_canonical_len, ExtentNode, FileState, ReadCounters, ReadStream, READ_NAVIGATION_WAVE,
};
use layerfs_content::filesystem::tree::pages::decoded::mapping_pages;
use layerfs_content::{ContentError, ContentResult, ObjectId};
use std::ops::Range;
use std::sync::{atomic::Ordering, Arc, PoisonError};

/// Bytes a sequential base read fetches past its window (layerfs-project
/// #97, owner-approved 2026-11-06), so the following windows find their
/// objects in the cache. The chunks a window lacks are demanded in one
/// upstream batch, not one read wave at a time.
const READ_AHEAD: u64 = 8 * 1024 * 1024;
/// Smallest cache allowance that reads ahead: two windows, the one being
/// read and what is fetched ahead, so a fetch never evicts the window it
/// fetched. A stream has at most two steps fetched past its last read (at
/// most two windows, 16 MiB): a step is a window ([`BEHIND_STEP`]) for a
/// whole-file stream of a large file, three quarters of a window for a
/// shorter whole file or a stream that began inside its file, and a quarter
/// window for a short-read file (`streams::SHORT_STEP`) until it has served
/// 33 MiB. So it holds no more than these two windows
/// (owner cap: 16 MiB); an allowance lets at most one fetch per two windows
/// run at once, and many streams share its room ([`Streams`], #412).
const READ_AHEAD_CACHE: usize = 2 * READ_AHEAD as usize;
/// Bytes one fetch behind the reads fetches, and how little a stream has
/// fetched past its read before the next one starts (#413): one window
/// ([`READ_AHEAD`]) for a whole-file stream of a large file, and three
/// quarters of a window for a whole-file stream of a file of at most 64 MiB
/// or for a stream that began inside its file. A fetch starts as soon as the
/// reads pass what the one before it fetched (a short-read file starts it with
/// no more than one step left), so a fetch-bound reader never waits on an idle
/// Store.
/// A short-read file (at most 64 MiB, until it has served 33 MiB, with at
/// most four streams followed) uses a quarter window instead, so a reader
/// stopping near 32 MiB wastes at most that step; a larger file or a busier
/// cache keeps the larger step, which keeps the Store busy.
/// With the leaf pages ahead riding along ([`CanonicalClient::read_ahead`])
/// a fetch is one demand, so the step's size sets the demands.
const BEHIND_STEP: u64 = READ_AHEAD;
/// Bytes a stream's first read-ahead fetches past the read that continues
/// it, with a fresh source (#413): that fetch is on the read's own path,
/// so it is kept small, and the steps behind the reads take over at once.
/// A read pattern of two adjacent reads (sniffing a header, a split read)
/// then waits for 2 MiB, not a window; a stream costs about one demand more.
const FIRST_RAMP: u64 = 2 * 1024 * 1024;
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

struct ReadThrough {
    waits: Vec<Arc<Fetching>>,
    inline: Option<(Arc<Fetching>, bool)>,
    continued: bool,
}

impl CanonicalClient {
    /// The read of `range` of chunked content `root` (`state`), made by
    /// `read` over the walk its stream kept, with its stream's read-ahead.
    /// Its own Workspace's fetches of `root` still running over the range are
    /// waited for first, so that Workspace fetches no byte twice; another
    /// Workspace's never are, whatever they fetch. A read that continues a
    /// followed stream and passes what it fetched, when the stream has
    /// nothing fetched past the read's start (its first window) or has no
    /// fresh source, first fetches the rest of its own range and up to
    /// [`READ_AHEAD`] past it in one demand of its own
    /// ([`Self::read_ahead`]), [`FIRST_RAMP`] past it when it is the stream's
    /// first with a fresh source. That fetch runs as the stream's fetch, so
    /// with a fresh source a read of its range arriving meanwhile waits for
    /// it rather than fetching the same chunks; a failure there fails this
    /// read. With a fresh source the stream's later windows are fetched
    /// behind the reads ([`Self::start_behind`]), in [`BEHIND_STEP`]s. Any
    /// other read fetches nothing ahead and starts a stream. Chunks fetched
    /// behind the reads enter bounded probation so untouched background
    /// readahead is evicted before demand-resident objects under pressure.
    pub(crate) fn read_streamed(
        &self,
        state: FileState,
        root: ObjectId,
        range: Range<u64>,
        read: impl FnOnce(&mut ReadStream, &StreamReader<'_>) -> ContentResult<ReadCounters>,
    ) -> ContentResult<()> {
        let ReadThrough {
            waits,
            inline: ahead,
            continued,
        } = self.read_through(root, range.clone(), state.logical_len);
        for fetching in waits {
            fetching.wait();
        }
        if let Some((fetching, probation)) = ahead {
            // Ends the stream's fetch however this one ends, even by a
            // failure or a panic: the reads waiting for it go on.
            let ended = Ended {
                cache: self.cache.clone(),
                fetching,
                listing: None,
            };
            let ahead = ended.fetching.range.clone();
            let planned = ahead.end;
            let stop = self.read_ahead(state, ahead, None, probation)?;
            self.read_ahead_stopped(&self.owner(), root, planned, range.end, stop);
            drop(ended);
        }
        let reader = self.stream_reader(!(self.fresh.is_some() && continued));
        self.read_walked(state, root, range.clone(), |walk| read(walk, &reader))?;
        self.start_behind(state, root, range.end);
        Ok(())
    }
    /// Records the read of `range` of `root` (of `length` bytes) in its
    /// stream. Answers its Workspace's fetches of `root` it must wait for,
    /// and what it must fetch ahead itself: when it continues a followed
    /// stream and passes what that stream fetched, the rest of its own range
    /// and up to [`READ_AHEAD`] past it, unless the background takes that
    /// over: it does when this client has a fresh source, the stream has
    /// fetched past the read's start, and a background fetch can run. A
    /// stream with nothing fetched past the read's start fetches its first
    /// window here, in the read's own demand, as without a fresh source; it
    /// would otherwise cost one demand more: the read's own wave, then the
    /// window behind it (#413). With a fresh source that first fetch reaches
    /// [`FIRST_RAMP`] past the read, not a window; a later one made here,
    /// because as many fetches as may run behind the reads do, is a window.
    /// What it fetches is registered as the stream's running fetch before it
    /// starts.
    fn read_through(&self, root: ObjectId, range: Range<u64>, length: u64) -> ReadThrough {
        let none = ReadThrough {
            waits: Vec::new(),
            inline: None,
            continued: false,
        };
        let (start, end) = (range.start, range.end);
        if self.resident {
            return none;
        }
        let Ok(mut state) = self.state() else {
            return none;
        };
        let capacity = state.cache.capacity();
        if capacity < READ_AHEAD_CACHE {
            return none;
        }
        let most = capacity / READ_AHEAD_CACHE;
        let waits = state.streams.running_over(&self.owner(), root, &range);
        let (read, limits) = ((start, end, length), (BEHIND_STEP, most));
        let followed = state.streams.follow(&self.owner(), root, read, limits);
        let continued = followed.is_some();
        let Some((until, first, allowed)) = followed.filter(|(until, ..)| end > *until) else {
            return ReadThrough {
                waits,
                inline: None,
                continued,
            };
        };
        if self.fresh.is_some() && until > start && state.streams.running() < most {
            return ReadThrough {
                waits,
                inline: None,
                continued,
            };
        }
        // A stream's first fetch with a fresh source ramps into probation; a
        // later one made here, because no fetch behind the reads could run, is
        // a whole window in normal LRU. Neither is more than the stream may
        // have now (#412).
        let (reach, probation) = match (&self.fresh, first) {
            (Some(_), true) => (allowed.of(FIRST_RAMP), true),
            (Some(_), false) => (allowed.of(READ_AHEAD), false),
            (None, _) => (allowed.window(READ_AHEAD), false),
        };
        let through = end.saturating_add(reach).min(length).max(end);
        // At most one window of the read itself: a larger read fetches the
        // rest of its own range on demand.
        let from = until.max(start).max(end.saturating_sub(READ_AHEAD));
        ReadThrough {
            waits,
            inline: Some((state.streams.fetch_inline(root, from..through), probation)),
            continued,
        }
    }
    /// Makes the read of `range` through the walk its stream kept when the
    /// stream's previous read ended at `range.start`, else through a new
    /// walk, and keeps the walk for the read that continues it: those kept
    /// last, at most one per [`READ_AHEAD_CACHE`] (#413). A failed read drops
    /// its walk.
    fn read_walked(
        &self,
        state: FileState,
        root: ObjectId,
        range: Range<u64>,
        read: impl FnOnce(&mut ReadStream) -> ContentResult<ReadCounters>,
    ) -> ContentResult<()> {
        let kept = self
            .state()
            .ok()
            .and_then(|mut cache| cache.streams.take_walk(&self.owner(), root, range.start));
        let mut walk = kept
            .filter(|walk| walk.state() == state)
            .unwrap_or_else(|| ReadStream::new(state));
        read(&mut walk)?;
        if range.end < state.logical_len {
            if let Ok(mut cache) = self.state() {
                let most = cache.cache.capacity() / READ_AHEAD_CACHE;
                cache.streams.keep_walk(&self.owner(), root, walk, most);
            }
        }
        Ok(())
    }
    /// After a read of `root` that ended at `end` succeeded: when this client
    /// has a fresh source and the read continued a followed stream that has
    /// no fetch running and less than its step fetched past `end`, fetches
    /// one step from where the stream's fetches stopped, on a thread kept for
    /// such fetches ([`Fetchers`], #413), so it has at most two steps (at
    /// most two windows) fetched past its read. The fetch before it brought
    /// the mapping leaves this one walks, so it is one demand: its chunks and
    /// the leaves of the fetch after it. It starts once the stream's last fetch
    /// has ended and while fewer fetches run in all, those inside reads
    /// counted, than one per [`READ_AHEAD_CACHE`]. A read that finds no place
    /// fetches a window itself ([`Self::read_through`]), even while an earlier
    /// fetch of its stream still runs: that one then counts as the stream's
    /// last, so a stream can have more than one running, within that limit. A
    /// stream its own Workspace pushes out of the table, or a Workspace whose
    /// closing token is set, cancels its fetch, which then demands nothing
    /// more and is no failure. The fetch is one attempt under its own demand custody: its
    /// failure is counted (`read_ahead_failures`) and fails no read by itself.
    /// The reads it was for then read on their own demand, as reads after a
    /// failed read-ahead always did. A demand whose outcome is unknown, as a
    /// failed disk read is on SQLite, quarantines the pooled reader that
    /// served it: its cause is kept in the pool's bounded reporting history,
    /// its connection is closed, and later demands borrow a healthy pooled
    /// reader. Nothing is retried.
    ///
    /// [`Fetchers`]: super::fetchers::Fetchers
    fn start_behind(&self, state: FileState, root: ObjectId, end: u64) {
        let Some((fresh, closing)) = &self.fresh else {
            return;
        };
        if closing.load(Ordering::Acquire) {
            return;
        }
        let owner = self.owner();
        let planned = {
            let Ok(mut cache) = self.state() else {
                return;
            };
            let capacity = cache.cache.capacity();
            if capacity < READ_AHEAD_CACHE {
                return;
            }
            let most = capacity / READ_AHEAD_CACHE;
            // Background chunk read-ahead lands in bounded probation (`capacity / 4`).
            // Keep two in-flight steps plus chunk/leaf charge overhead inside
            // probation (`7/16` per step: 7 MiB on 64 MiB daemon, floored at
            // `SHORT_STEP` 2 MiB on 16 MiB Store-service) so active streams do
            // not self-evict unread chunks from probation before reading them.
            let probation = cache.cache.probation_limit() as u64;
            let step = (probation.saturating_mul(7) / 16).clamp(SHORT_STEP, BEHIND_STEP);
            let probation_room = probation.saturating_mul(3) / 4;
            cache.streams.start_fetching(
                &owner,
                root,
                end,
                state.logical_len,
                (step, most, probation_room),
            )
        };
        let Some(fetching) = planned else {
            return;
        };
        let client = CanonicalClient::with_cache(fresh(), None, self.cache.clone());
        let mut ended = Ended {
            cache: self.cache.clone(),
            fetching,
            listing: None,
        };
        let cache = self.cache.clone();
        // A thread that cannot start drops its fetch and `Ended` with it,
        // and the caller counts the failure: nothing was fetched and its
        // reads read on their own demand.
        let started = self.cache.fetchers.run(Box::new(move |listing| {
            ended.listing = Some(listing);
            // The fetch is counted once its thread runs it.
            if let Ok(mut state) = client.state() {
                state.work.background_read_aheads =
                    state.work.background_read_aheads.saturating_add(1);
            }
            // Count a failure, or a panic, before the thread is listed idle.
            let mut failure = FailureOnDrop { cache, armed: true };
            let range = ended.fetching.range.clone();
            let planned = range.end;
            let fetched = client.read_ahead(state, range, Some(&ended.fetching), true);
            match fetched {
                // Cancelled: its stream was dropped or its Workspace is closing.
                _ if ended.fetching.cancelled() => failure.armed = false,
                Ok(stop) => {
                    client.read_ahead_stopped(&owner, root, planned, end, stop);
                    failure.armed = false;
                }
                Err(_) => {}
            }
            drop(failure);
            // Before the thread is listed: this may be the last use of a
            // closing Workspace, and the next fetch may be another one's.
            drop(client);
            drop(ended);
        }));
        if !started {
            if let Ok(mut cache) = self.state() {
                cache.work.read_ahead_failures = cache.work.read_ahead_failures.saturating_add(1);
            }
        }
    }
    /// Places the chunks of `range` of chunked content `state` that the
    /// cache lacks in the cache, demanded in one upstream batch, and returns
    /// where that stopped: `range.end`, or the first page or chunk past the
    /// cuts. The mapping pages on the way are demanded a level at a time, at
    /// most [`AHEAD_PAGES`] per level, and at most [`AHEAD_IDS`] chunks the
    /// cache lacks are fetched, each named once. The leaves past where it
    /// stopped that the bottom branch pages name, up to [`READ_AHEAD`] past
    /// it, each once and only if neither cached nor kept decoded, ride along
    /// in the same demand while it has room under [`AHEAD_IDS`] (a leaf, at
    /// most 8 KiB, is smaller than any chunk that bound allows for): so the
    /// next read-ahead of the stream, inline or behind the reads, finds the
    /// leaves it walks cached and is one demand instead of two (#413). The
    /// leaves are not part of the chunk bytes a
    /// stream's earned or shared step bounds: they ride up to one window, at
    /// most [`AHEAD_PAGES`] per level. They are objects of this file's own mapping
    /// (`state`), named by pages this walk decoded and checked against their
    /// identity as any demanded object is, so no other root or content can
    /// supply them; the next walk decodes and checks them as it would
    /// demanded ones. They take a few slots of the cache's allowance (about
    /// four 8 KiB pages per 8 MiB window), and are evicted as anything cached
    /// is; the batch counts as a metadata batch (`metadata_batches`). Nothing
    /// is written anywhere and no fetched byte is held past the call except
    /// in the cache. A failure is answered to the caller and keeps nothing of
    /// the batch. A background fetch whose stream was dropped or whose
    /// Workspace is closing (`cancel`) demands nothing more.
    pub(crate) fn read_ahead(
        &self,
        state: FileState,
        range: Range<u64>,
        cancel: Option<&Fetching>,
        probation: bool,
    ) -> ContentResult<u64> {
        let cancelled = || cancel.is_some_and(Fetching::cancelled);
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
        // Leaves past this fetch that the branch pages it decodes name: the
        // next read-ahead's walk would demand them on their own, so they ride
        // along with this fetch's chunks.
        let mut next_leaves: Vec<(u64, ObjectId)> = Vec::new();
        while !level.is_empty() {
            if cancelled() {
                return Ok(range.start);
            }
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
            let wanted: Vec<(ObjectId, bool)> =
                pages.iter().map(|page| (page.id, page.root)).collect();
            let nodes = mapping_pages(self, &wanted)?;
            level = Vec::new();
            for (page, node) in pages.iter().zip(nodes) {
                if node.level() != page.level
                    || node.logical_len() != page.bytes
                    || node.extent_count() != page.extents
                {
                    return Err(ContentError::InvalidRecord("mapping page summary"));
                }
                match node.as_ref() {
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
                            let child_base = page
                                .base
                                .checked_add(bytes)
                                .ok_or(ContentError::LengthOverflow)?;
                            if child_level == 0 {
                                next_leaves.push((child_base, child.child_object_id));
                            }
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
            let (mut cached, mut seen) = (self.state()?, std::collections::BTreeSet::new());
            for (at, id) in reached {
                if cached.cache.hold(id) || !seen.insert(id) {
                    continue;
                }
                if chunks.len() == AHEAD_IDS {
                    end = at;
                    break;
                }
                chunks.push(id);
            }
        }
        // Filtered by where this fetch finally stopped: the leaves before it
        // were walked here (and are kept), those after it are the next
        // read-ahead's.
        let next = end..end.saturating_add(READ_AHEAD);
        next_leaves.retain(|(base, _)| next.contains(base));
        let next_leaves = next_leaves.into_iter().map(|(_, id)| id).collect();
        let next_leaves = self.cache.decoded.lacks_mappings(next_leaves)?;
        {
            let (mut cached, mut seen) = (self.state()?, std::collections::BTreeSet::new());
            for id in next_leaves {
                if cached.cache.hold(id) || !seen.insert(id) {
                    continue;
                }
                if chunks.len() == AHEAD_IDS {
                    break;
                }
                chunks.push(id);
            }
        }
        if cancelled() {
            return Ok(range.start);
        }
        if probation {
            self.fetch_ahead_probation(&chunks)?;
        } else {
            self.fetch_ahead(&chunks)?;
        }
        Ok(end)
    }
    /// Whose streams this client's reads continue.
    fn owner(&self) -> Owner {
        Owner(self.fresh.as_ref().map(|(_, closing)| closing.clone()))
    }
    /// After a successful [`Self::read_ahead`] planned up to `planned` for
    /// `owner`'s read of `root` that ended at `read`: its stream has fetched
    /// only up to `stop`, so the read that passes `stop` reads ahead again. A
    /// failed read-ahead leaves the stream as it was planned: nothing is
    /// retried.
    pub(crate) fn read_ahead_stopped(
        &self,
        owner: &Owner,
        root: ObjectId,
        planned: u64,
        read: u64,
        stop: u64,
    ) {
        if let Ok(mut state) = self.state() {
            state.streams.stopped(owner, root, planned, read, stop);
        }
    }
    /// Demands the `ids` the cache lacks in one upstream batch and caches
    /// them, each checked against the identity demanded for it, as any
    /// demanded object is; a failed batch caches none.
    pub(super) fn fetch_ahead(&self, ids: &[ObjectId]) -> ContentResult<()> {
        self.fetch_ahead_placing(ids, false)
    }
    /// The same verified batch fetch for sequential background chunk
    /// read-ahead: objects enter bounded probation until repeated demand
    /// promotes them into the normal LRU.
    pub(super) fn fetch_ahead_probation(&self, ids: &[ObjectId]) -> ContentResult<()> {
        self.fetch_ahead_placing(ids, true)
    }
    fn fetch_ahead_placing(&self, ids: &[ObjectId], probation: bool) -> ContentResult<()> {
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
            let evictions = if probation {
                state.cache.insert_probation(id, Arc::clone(&body), false)
            } else {
                state.cache.insert(id, Arc::clone(&body))
            };
            state.work.evictions = state.work.evictions.saturating_add(evictions);
            observed.add(&body);
        }
        observed.default_verified_fallbacks = fallbacks;
        observed.record(&mut state.work);
        Ok(())
    }
}

/// Ends one fetch however the thread that makes it ends, even by a panic: it
/// no longer counts as running, and the reads waiting for it go on. Its
/// thread, behind the reads, is listed as idle under the same lock, so
/// whoever sees that the fetch ended finds the thread.
struct Ended {
    cache: Arc<CanonicalCache>,
    fetching: Arc<Fetching>,
    listing: Option<Listing>,
}
impl Drop for Ended {
    fn drop(&mut self) {
        let mut state = self
            .cache
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        drop(self.listing.take());
        state.streams.ended(&self.fetching);
        drop(state);
        self.fetching.finish();
    }
}

/// Counts a background fetch as a failure as it leaves its closure unused:
/// on an error (the `armed` flag was left on) or on a panic. It is dropped
/// before the thread is listed idle, so a read that waits for the fetch to
/// end sees the count.
struct FailureOnDrop {
    cache: Arc<CanonicalCache>,
    armed: bool,
}
impl Drop for FailureOnDrop {
    fn drop(&mut self) {
        if self.armed {
            let mut state = self
                .cache
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state.work.read_ahead_failures = state.work.read_ahead_failures.saturating_add(1);
        }
    }
}
