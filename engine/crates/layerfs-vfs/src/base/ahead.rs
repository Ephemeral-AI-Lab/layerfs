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
use super::cache::{check_verified, CanonicalCache, Intent};
use super::fetch::{
    count_fallbacks, Acquired, CanonicalClient, WithIntent, DEMAND_BYTES, DEMAND_IDS,
};
use super::fetchers::Listing;
use super::streams::{Fetching, Owner, LEAST_AHEAD};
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
/// Smallest cache allowance that reads ahead: two windows (`16 MiB`). An
/// allowance lets at most one background fetch per two windows run at once.
/// On mounted reads (`self.fresh.is_some()`, #1958), continuing chunk reads
/// enter FIFO probation and never promote on `Intent::Scan`; both background
/// steps and inline fallbacks size against `probation_available()` (`avail`,
/// at least `capacity / 4`): background `step` is `(avail * 7 / 16).clamp(LEAST_AHEAD, BEHIND_STEP)`,
/// inline fallback reach is `(avail * 7 / 8).clamp(LEAST_AHEAD, READ_AHEAD)`,
/// and two-step shared room is `avail * 7 / 8`.
const READ_AHEAD_CACHE: usize = 2 * READ_AHEAD as usize;
/// Upper bound on one background fetch step behind the reads (#413, #1958).
/// Reduced by `probation_available()` on mounted reads, to `THREE_QUARTERS`
/// (`6 MiB`) for files `<= 64 MiB` or mid-file starts, and to `SHORT_STEP`
/// (`2 MiB`) for a lone short-read file until `33 MiB` served.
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
    /// other read fetches nothing ahead and starts a stream. What is fetched
    /// ahead is cached like any other object, within the allowance.
    pub(crate) fn read_streamed(
        &self,
        state: FileState,
        root: ObjectId,
        range: Range<u64>,
        read: impl FnOnce(&mut ReadStream, &WithIntent<'_>) -> ContentResult<ReadCounters>,
    ) -> ContentResult<()> {
        let (waits, ahead, continued) = self.read_through(root, range.clone(), state.logical_len);
        for fetching in waits {
            fetching.wait();
        }
        let scan = self.fresh.is_some() && continued;
        if let Some(fetching) = ahead {
            // Ends the stream's fetch however this one ends, even by a
            // failure or a panic: the reads waiting for it go on.
            let ended = Ended {
                cache: self.cache.clone(),
                fetching,
                listing: None,
                count_failure: false,
            };
            let ahead = ended.fetching.range.clone();
            let planned = ahead.end;
            let stop = self.read_ahead(state, ahead, None, scan.then_some(range.end))?;
            self.read_ahead_stopped(&self.owner(), root, planned, range.end, stop);
            drop(ended);
        }
        let reader = WithIntent(self, if scan { Intent::Scan } else { Intent::Demand });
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
    /// `FIRST_RAMP.min(avail * 7 / 8)` past the read; a later inline fallback
    /// reaches `(avail * 7 / 8).clamp(LEAST_AHEAD, READ_AHEAD)` using probation.
    /// What it fetches is registered as the stream's running fetch before it
    /// starts.
    fn read_through(
        &self,
        root: ObjectId,
        range: Range<u64>,
        length: u64,
    ) -> (Vec<Arc<Fetching>>, Option<Arc<Fetching>>, bool) {
        let (start, end) = (range.start, range.end);
        if self.resident {
            return (Vec::new(), None, false);
        }
        let Ok(mut state) = self.state() else {
            return (Vec::new(), None, false);
        };
        let capacity = state.cache.capacity();
        if capacity < READ_AHEAD_CACHE {
            return (Vec::new(), None, false);
        }
        let most = capacity / READ_AHEAD_CACHE;
        let waits = state.streams.running_over(&self.owner(), root, &range);
        let fresh = self.fresh.is_some();
        let avail = state.cache.probation_available() as u64;
        let avail_room = if fresh {
            avail.saturating_mul(7) / 8
        } else {
            u64::MAX
        };
        let (read, limits) = ((start, end, length), (BEHIND_STEP, most, avail_room));
        let (continued, followed) = state
            .streams
            .follow(&self.owner(), root, read, limits, fresh);
        let Some((until, first, allowed)) = followed else {
            return (waits, None, continued);
        };
        // A stream's first fetch with a fresh source ramps; a later one made
        // here, because no fetch behind the reads could run, is bounded by
        // available probation room (#1958). Neither exceeds earned/shared room.
        let reach = match (&self.fresh, first) {
            (Some(_), true) => allowed.of(FIRST_RAMP.min(avail.saturating_mul(7) / 8)),
            (Some(_), false) => {
                allowed.of((avail.saturating_mul(7) / 8).clamp(LEAST_AHEAD, READ_AHEAD))
            }
            (None, _) => allowed.window(READ_AHEAD),
        };
        let through = end.saturating_add(reach).min(length).max(end);
        // At most one window of the read itself: a larger read fetches the
        // rest of its own range on demand.
        let from = until.max(start).max(end.saturating_sub(READ_AHEAD));
        let ahead = state.streams.fetch_inline(root, from..through);
        (waits, Some(ahead), continued)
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
            let avail = cache.cache.probation_available() as u64;
            let step = (avail.saturating_mul(7) / 16).clamp(LEAST_AHEAD, BEHIND_STEP);
            let avail_room = avail.saturating_mul(7) / 8;
            cache.streams.start_fetching(
                &owner,
                root,
                end,
                state.logical_len,
                (step, most, avail_room),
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
            count_failure: true,
        };
        // A thread that cannot start drops its closure and `Ended` with it,
        // counting the failure before removing the fetch or waking waiters.
        let _ = self.cache.fetchers.run(Box::new(move |listing| {
            ended.listing = Some(listing);
            if let Ok(mut state) = client.state() {
                state.work.background_read_aheads =
                    state.work.background_read_aheads.saturating_add(1);
            }
            let range = ended.fetching.range.clone();
            let planned = range.end;
            let fetched = client.read_ahead(state, range, Some(&ended.fetching), None);
            match fetched {
                // Cancelled: its stream was dropped or its Workspace is closing.
                _ if ended.fetching.cancelled() => ended.count_failure = false,
                Ok(stop) => {
                    client.read_ahead_stopped(&owner, root, planned, end, stop);
                    ended.count_failure = false;
                }
                Err(_) => {}
            }
            // Drop before the thread is listed idle: this may be the last use
            // of a closing Workspace, and the next fetch may be another one's.
            drop(client);
            drop(ended);
        }));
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
        scan_end: Option<u64>,
    ) -> ContentResult<u64> {
        let (first_intent, rest_intent, page_intent) = match (cancel.is_some(), scan_end.is_some())
        {
            (true, _) => (Intent::Prefetch, Intent::Prefetch, Intent::Scan),
            (false, true) => (Intent::Scan, Intent::Prefetch, Intent::Scan),
            (false, false) => (Intent::Demand, Intent::Demand, Intent::Demand),
        };
        let page_reader = WithIntent(self, page_intent);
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
            let nodes = mapping_pages(&page_reader, &wanted)?;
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
                                base: child_base,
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
        let mut first_count = 0usize;
        let mut seen = std::collections::BTreeSet::new();
        {
            let mut cached = self.state()?;
            for (at, id) in reached {
                if cached.cache.hold(id) || !seen.insert(id) {
                    continue;
                }
                if chunks.len() == AHEAD_IDS {
                    end = at;
                    break;
                }
                first_count +=
                    usize::from(first_intent == rest_intent || scan_end.is_some_and(|l| at < l));
                chunks.push(id);
            }
        }
        let next = end..end.saturating_add(READ_AHEAD);
        let next_leaves = next_leaves
            .into_iter()
            .filter(|(b, _)| next.contains(b))
            .map(|(_, id)| id)
            .collect();
        let next_leaves = self.cache.decoded.lacks_mappings(next_leaves)?;
        let mut cached = self.state()?;
        for id in next_leaves {
            if chunks.len() == AHEAD_IDS {
                break;
            }
            if !cached.cache.hold(id) && seen.insert(id) {
                chunks.push(id);
            }
        }
        drop(cached);
        if cancelled() {
            return Ok(range.start);
        }
        self.fetch_ahead_intents(&chunks, first_count, first_intent, rest_intent)?;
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
        self.fetch_ahead_intents(ids, ids.len(), Intent::Demand, Intent::Demand)
    }
    fn fetch_ahead_intents(
        &self,
        ids: &[ObjectId],
        first_count: usize,
        first: Intent,
        rest: Intent,
    ) -> ContentResult<()> {
        let (mut wanted, mut first_wanted) = (Vec::new(), 0usize);
        {
            let mut state = self.state()?;
            for (i, &id) in ids.iter().enumerate() {
                if !state.cache.within(id, usize::MAX) {
                    first_wanted += usize::from(i < first_count);
                    wanted.push(id);
                }
            }
            if !wanted.is_empty() {
                state.work.cache_misses =
                    state.work.cache_misses.saturating_add(wanted.len() as u64);
                state.work.upstream_batches = state.work.upstream_batches.saturating_add(1);
            }
        }
        if wanted.is_empty() {
            return Ok(());
        }
        // No cache lock spans transport, provider service or authentication.
        let (fetched, fallbacks) = count_fallbacks(|| self.source.read_verified_batch(&wanted))?;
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
        for (i, (id, value)) in wanted.into_iter().zip(fetched).enumerate() {
            let body = Arc::new(value.into_bytes());
            state.admit(
                id,
                Arc::clone(&body),
                if i < first_wanted { first } else { rest },
            );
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
    count_failure: bool,
}
impl Drop for Ended {
    fn drop(&mut self) {
        let mut state = self
            .cache
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.count_failure {
            state.work.read_ahead_failures = state.work.read_ahead_failures.saturating_add(1);
        }
        drop(self.listing.take());
        state.streams.ended(&self.fetching);
        drop(state);
        self.fetching.finish();
    }
}
