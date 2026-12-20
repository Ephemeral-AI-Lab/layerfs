//! Sequential read-ahead of chunked content (layerfs-project #97, #272,
//! #413). A read that continues a followed stream ([`Streams`]) has the
//! chunks ahead of it fetched into the cache, so the windows after it are
//! served from memory. With a fresh source
//! ([`CanonicalClient::with_fresh_source`]) a stream's first window is fetched
//! inside the read that continues it, as without one, together with that
//! read's own range, and every later window is fetched in the background,
//! behind the read that planned it; each under its own demand custody.
//! Without a fresh source every window is fetched inside the read that needs
//! it, and its failure is that read's. The read itself walks the mapping
//! with the walk its stream kept ([`ReadStream`]), so a stream acquires and
//! decodes each mapping page once instead of once per read.
//!
//! [`Streams`]: super::streams::Streams
use super::cache::CanonicalCache;
use super::fetch::{check_verified, Acquired, CanonicalClient, DEMAND_BYTES, DEMAND_IDS};
use super::streams::Fetching;
use layerfs_content::file::cdc::MAXIMUM_CHUNK_BYTES;
use layerfs_content::file::mapping::{
    chunk_canonical_len, decode_node_with_context, ExtentNode, FileState, ReadStream,
    READ_NAVIGATION_WAVE,
};
use layerfs_content::{AuthenticatedObjects, ContentError, ContentResult, ObjectId};
use layerfs_telemetry::timer::{Active, TimingScope};
use std::io::Write;
use std::ops::Range;
use std::sync::{Arc, PoisonError};

/// Bytes a sequential base read fetches past its window (layerfs-project
/// #97, owner-approved 2026-11-06), so the following windows find their
/// objects in the cache. The chunks a window lacks are demanded in one
/// upstream batch, not one read wave at a time.
const READ_AHEAD: u64 = 8 * 1024 * 1024;
/// Smallest cache allowance that reads ahead: two windows, the one being
/// read and what is fetched ahead, so a fetch never evicts the window it
/// fetched. A stream has less than one and a half [`READ_AHEAD`] (12 MiB)
/// fetched past its last read, or 13 MiB when its last step reaches the end
/// of its file: a read fetching inline fetches up to one window past its end
/// ([`FIRST_RAMP`] with a fresh source), and a fetch behind the reads starts
/// only once less than [`BEHIND_STEP`] is left and fetches one step from
/// there, or to the end of the file when less than 1 MiB would be left
/// (#413). So it holds no more than these two windows (owner cap: 16 MiB);
/// an allowance follows at most one stream per two windows.
const READ_AHEAD_CACHE: usize = 2 * READ_AHEAD as usize;
/// Bytes one fetch behind the reads fetches, and how little a stream has
/// fetched past its read before the next one starts (#413): three quarters
/// of [`READ_AHEAD`] (6 MiB). A fetch starts as soon as the reads pass what
/// the one before it fetched, so a fetch-bound reader never waits on an
/// idle Store, and two steps (12 MiB) stay within one and a half windows.
/// A whole window per fetch with a half-window trigger costs fewer demands
/// but leaves the Store idle while the reads take half a window, once per
/// window (mnt-ro +14-18 % on the gh-413 bench). With the leaf pages ahead
/// riding along ([`CanonicalClient::read_ahead`]) a fetch is one demand, so
/// the step's size sets the demands: 16 for a mounted 64 MiB read at 6 MiB,
/// 20 at 4 MiB, 20 for main's inline 8 MiB windows of two demands each.
const BEHIND_STEP: u64 = READ_AHEAD / 4 * 3;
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
    /// The read of `range` of chunked content `root` (`state`), appended to
    /// `sink`, with its stream's read-ahead. Background fetches of `root`
    /// still running over the range are waited for first, so no byte is
    /// fetched twice. A read that continues a followed stream and passes
    /// what it fetched, when the stream has nothing fetched past the read's
    /// start (its first window) or has no fresh source, first fetches the rest
    /// of its own range and up to [`READ_AHEAD`] past it in one demand
    /// ([`Self::read_ahead`]), [`FIRST_RAMP`] past it with a fresh source.
    /// That fetch runs as the stream's fetch, so a read of its range arriving
    /// meanwhile waits for it rather than fetching the same chunks. Without
    /// a fresh source a failure there fails this read; with one, that fetch
    /// has custody of its own: it is counted (`inline_read_aheads`), its
    /// failure is counted (`read_ahead_failures`) and is no read's, and the
    /// read is then served on its own demand. Its range stays fetched for
    /// the stream, so the reads within it read on their own demand, and the
    /// stream reads ahead again behind the read that leaves less than a step
    /// of it. With a fresh source the stream's later windows are fetched
    /// behind the reads ([`Self::start_behind`]), in [`BEHIND_STEP`]s. Any
    /// other read fetches nothing ahead and starts a stream. What is fetched
    /// ahead is cached like any other object, within the allowance.
    pub(crate) fn read_streamed(
        &self,
        state: FileState,
        root: ObjectId,
        range: Range<u64>,
        sink: &mut dyn Write,
        scope: &TimingScope<'_, Active>,
    ) -> ContentResult<()> {
        let (waits, ahead) = self.read_through(root, range.clone(), state.logical_len);
        for fetching in waits {
            fetching.wait();
        }
        if let Some(fetching) = ahead {
            // Ends the stream's fetch however this one ends, even by a
            // failure or a panic: the reads waiting for it go on.
            let ended = Ended {
                cache: self.cache.clone(),
                fetching,
            };
            let ahead = ended.fetching.range.clone();
            let planned = ahead.end;
            match &self.fresh {
                Some(fresh) => {
                    let client = CanonicalClient::with_cache(fresh(), None, self.cache.clone());
                    match client.read_ahead(state, ahead, None) {
                        Ok(stop) => self.read_ahead_stopped(root, planned, range.end, stop),
                        Err(_) => {
                            if let Ok(mut cache) = self.state() {
                                cache.work.read_ahead_failures =
                                    cache.work.read_ahead_failures.saturating_add(1);
                            }
                        }
                    }
                }
                None => {
                    let stop = self.read_ahead(state, ahead, None)?;
                    self.read_ahead_stopped(root, planned, range.end, stop);
                }
            }
            drop(ended);
        }
        self.read_walked(state, root, range.clone(), sink, scope)?;
        self.start_behind(state, root, range.end);
        Ok(())
    }
    /// Records the read of `range` of `root` (of `length` bytes) in its
    /// stream. Answers the background fetches of `root` it must wait for,
    /// and what it must fetch ahead itself: when it continues a followed
    /// stream and passes what that stream fetched, the rest of its own range
    /// and up to [`READ_AHEAD`] past it, unless the background takes that
    /// over: it does when this client has a fresh source, the stream has
    /// fetched past the read's start, and a background fetch can run. A
    /// stream with nothing fetched past the read's start fetches its first
    /// window here, in the read's own demand, as without a fresh source; it
    /// would otherwise cost one demand more: the read's own wave, then the
    /// window behind it (#413). With a fresh source that first fetch reaches
    /// [`FIRST_RAMP`] past the read, not a window. What it fetches is
    /// registered as the stream's running fetch before it starts.
    fn read_through(
        &self,
        root: ObjectId,
        range: Range<u64>,
        length: u64,
    ) -> (Vec<Arc<Fetching>>, Option<Arc<Fetching>>) {
        let (start, end) = (range.start, range.end);
        if self.resident {
            return (Vec::new(), None);
        }
        let Ok(mut state) = self.state() else {
            return (Vec::new(), None);
        };
        let capacity = state.cache.capacity();
        if capacity < READ_AHEAD_CACHE {
            return (Vec::new(), None);
        }
        let most = capacity / READ_AHEAD_CACHE;
        let waits = state.streams.running_over(root, &range);
        let until = state.streams.follow(root, start, end, most);
        let Some(until) = until.filter(|until| end > *until) else {
            return (waits, None);
        };
        if self.fresh.is_some() && until > start && state.streams.running() < most {
            return (waits, None);
        }
        if self.fresh.is_some() {
            state.work.inline_read_aheads = state.work.inline_read_aheads.saturating_add(1);
        }
        // A stream's first fetch with a fresh source ramps; one made here
        // because no fetch behind the reads can run is a whole window.
        let reach = if self.fresh.is_some() && until <= start {
            FIRST_RAMP
        } else {
            READ_AHEAD
        };
        let through = end.saturating_add(reach).min(length).max(end);
        // At most one window of the read itself: a larger read fetches the
        // rest of its own range on demand.
        let from = until.max(start).max(end.saturating_sub(READ_AHEAD));
        (waits, Some(state.streams.fetch_inline(root, from..through)))
    }
    /// Reads `range` through the walk its stream kept when the stream's
    /// previous read ended at `range.start`, else through a new walk, and
    /// keeps the walk for the read that continues it, at most one per
    /// followed stream (#413). A failed read drops its walk.
    fn read_walked(
        &self,
        state: FileState,
        root: ObjectId,
        range: Range<u64>,
        sink: &mut dyn Write,
        scope: &TimingScope<'_, Active>,
    ) -> ContentResult<()> {
        let kept = self
            .state()
            .ok()
            .and_then(|mut cache| cache.streams.take_walk(root, range.start));
        let mut walk = kept
            .filter(|walk| walk.state() == state)
            .unwrap_or_else(|| ReadStream::new(state));
        walk.read(self, range.clone(), sink, scope)?;
        if range.end < state.logical_len {
            if let Ok(mut cache) = self.state() {
                let most = cache.cache.capacity() / READ_AHEAD_CACHE;
                cache.streams.keep_walk(root, walk, most);
            }
        }
        Ok(())
    }
    /// After a read of `root` that ended at `end` succeeded: when this client
    /// has a fresh source and the read continued a followed stream that has
    /// no fetch running and less than [`BEHIND_STEP`] fetched past `end`,
    /// fetches one step from where the stream's fetches stopped, on a thread
    /// of its own (#413), so it has less than one and a half windows fetched
    /// past its read. The fetch before it brought the mapping leaves this
    /// one walks, so it is one demand: its chunks and the leaves of the
    /// fetch after it. At most one fetch runs per stream, and at most as many in all
    /// as the cache follows streams. A stream the cache drops cancels its
    /// fetch, which then demands nothing more. The fetch is one attempt
    /// under its own demand custody: its failure is counted
    /// (`read_ahead_failures`) and is no read's, and the reads it was for then
    /// read on their own demand, as reads after a failed read-ahead always
    /// did. Nothing is retried.
    fn start_behind(&self, state: FileState, root: ObjectId, end: u64) {
        let Some(fresh) = &self.fresh else {
            return;
        };
        let planned = {
            let Ok(mut cache) = self.state() else {
                return;
            };
            let capacity = cache.cache.capacity();
            if capacity < READ_AHEAD_CACHE {
                return;
            }
            let most = capacity / READ_AHEAD_CACHE;
            let planned =
                cache
                    .streams
                    .start_fetching(root, end, state.logical_len, BEHIND_STEP, most);
            if planned.is_some() {
                cache.work.background_read_aheads =
                    cache.work.background_read_aheads.saturating_add(1);
            }
            planned
        };
        let Some(fetching) = planned else {
            return;
        };
        let client = CanonicalClient::with_cache(fresh(), None, self.cache.clone());
        let ended = Ended {
            cache: self.cache.clone(),
            fetching,
        };
        let spawned = std::thread::Builder::new()
            .name("layerfs-read-ahead".to_owned())
            .spawn(move || {
                let range = ended.fetching.range.clone();
                let planned = range.end;
                let fetched = client.read_ahead(state, range, Some(&ended.fetching));
                match fetched {
                    _ if ended.fetching.cancelled() => {}
                    Ok(stop) => client.read_ahead_stopped(root, planned, end, stop),
                    Err(_) => {
                        if let Ok(mut cache) = client.state() {
                            cache.work.read_ahead_failures =
                                cache.work.read_ahead_failures.saturating_add(1);
                        }
                    }
                }
                drop(ended);
            });
        // A thread that could not start dropped its fetch, and `Ended` with
        // it: nothing was fetched and its reads read on their own demand.
        drop(spawned);
    }
    /// Places the chunks of `range` of chunked content `state` that the
    /// cache lacks in the cache, demanded in one upstream batch, and returns
    /// where that stopped: `range.end`, or the first page or chunk past the
    /// cuts. The mapping pages on the way are demanded a level at a time, at
    /// most [`AHEAD_PAGES`] per level, and at most [`AHEAD_IDS`] chunks the
    /// cache lacks are fetched, each named once. The leaves past where it
    /// stopped that the decoded bottom branch pages name, up to
    /// [`READ_AHEAD`] past it, each once, ride along in the same demand
    /// while it has room under
    /// [`AHEAD_IDS`] (a leaf, at most 8 KiB, is smaller than any chunk that
    /// bound allows for): so the next read-ahead of the stream, inline or
    /// behind the reads, finds the leaves it walks cached and is one demand
    /// instead of two (#413). They are objects of this file's own mapping
    /// (`state`), named by pages this walk decoded and checked against their
    /// identity as any demanded object is, so no other root or content can
    /// supply them; the next walk decodes and checks them as it would
    /// demanded ones. They take a few slots of the cache's allowance (about
    /// four 8 KiB pages per 8 MiB window), and are evicted as anything cached
    /// is; the batch counts as a metadata batch (`metadata_batches`). Nothing
    /// is written anywhere and no fetched byte is held past the call except
    /// in the cache. A failure is answered to the caller and keeps nothing of
    /// the batch: it fails the read only without a fresh source
    /// ([`Self::read_streamed`]). A background fetch whose stream was
    /// dropped (`cancel`) demands nothing more.
    pub(crate) fn read_ahead(
        &self,
        state: FileState,
        range: Range<u64>,
        cancel: Option<&Fetching>,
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
            let ids: Vec<ObjectId> = pages.iter().map(|page| page.id).collect();
            let values = self.read_canonical_batch(&ids)?;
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
        {
            // Filtered by where this fetch finally stopped: the leaves
            // before it were walked here (and are cached), those after it
            // are the next read-ahead's.
            let (cached, mut seen) = (self.state()?, std::collections::BTreeSet::new());
            let reach = end.saturating_add(READ_AHEAD);
            for (base, id) in next_leaves {
                if base < end || cached.cache.within(id, usize::MAX) || !seen.insert(id) {
                    continue;
                }
                if base >= reach || chunks.len() == AHEAD_IDS {
                    break;
                }
                chunks.push(id);
            }
        }
        if cancelled() {
            return Ok(range.start);
        }
        self.fetch_ahead(&chunks)?;
        Ok(end)
    }
    /// After a successful [`Self::read_ahead`] planned up to `planned` for
    /// the read of `root` that ended at `read`: its stream has fetched only
    /// up to `stop`, so the read that passes `stop` reads ahead again. A
    /// failed read-ahead leaves the stream as it was planned: nothing is
    /// retried.
    pub(crate) fn read_ahead_stopped(&self, root: ObjectId, planned: u64, read: u64, stop: u64) {
        if let Ok(mut state) = self.state() {
            state.streams.stopped(root, planned, read, stop);
        }
    }
    /// Demands the `ids` the cache lacks in one upstream batch and caches
    /// them, each checked against the identity demanded for it, as any
    /// demanded object is; a failed batch caches none. The fetched bytes
    /// move into the cache without a copy (#413).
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
            observed.add(value.as_bytes());
            let evictions = state.cache.insert_owned(id, value.into_bytes());
            state.work.evictions = state.work.evictions.saturating_add(evictions);
        }
        observed.default_verified_fallbacks = fallbacks;
        observed.record(&mut state.work);
        Ok(())
    }
}

/// Ends one background fetch however its thread ends, even by a panic: it
/// no longer counts as running, and the reads waiting for it go on.
struct Ended {
    cache: Arc<CanonicalCache>,
    fetching: Arc<Fetching>,
}
impl Drop for Ended {
    fn drop(&mut self) {
        self.cache
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .streams
            .ended(&self.fetching);
        self.fetching.finish();
    }
}
