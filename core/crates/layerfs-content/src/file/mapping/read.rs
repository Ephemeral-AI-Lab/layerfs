//! Bounded extent traversal and ordered payload demand.
//!
//! A read walks the mapping with one [`MappingWalk`]: on a miss it asks for the
//! page and the following pages of its level that the range reaches, at most
//! [`READ_NAVIGATION_WAVE`] per provider call, so navigation costs no more calls
//! than a level-by-level read and never one point call per visited page. Payload
//! demands go through an [`ObjectBatcher`] (#272): a lookahead of
//! extents is looked up by canonical length once and fetched in calls cut by
//! exact bytes within the read's [`ReadBudget`]; a provider with no lengths is
//! read in waves of [`READ_WAVE_OBJECTS`] payloads, as before. Each call's
//! demands are then served in logical order. A payload demanded more than once
//! in a call is read once and borrowed; it is never cloned per demand. A call is
//! released before the next one, so a long read never holds the whole file
//! payload.
//!
//! A caller that reads several ascending ranges of the same file - the retained
//! runs of one known edit are the case this exists for - uses [`RangeCursor`]
//! instead of calling [`read_range`] once per range. The cursor keeps one walk
//! for the whole sequence, so a range resumes where the previous one stopped and
//! never descends from the root again, and the pages it acquires go through the
//! caller's [`PageCache`]; every other part of the read is the bounded one above.

use std::io::Write;
use std::ops::Range;
use std::sync::Arc;

use layerfs_telemetry::timer::{Active, TimingScope};

use crate::error::{ContentError, ContentResult};
use crate::file::cdc;
use crate::file::mapping::codec::decode_chunk_payload;
use crate::file::mapping::node::{ExtentSlice, FileState};
use crate::file::mapping::walk::{MappingWalk, PageSource};
use crate::filesystem::tree::pages::decoded::DecodedPages;
use crate::object::batch::{BatchCounters, ObjectBatcher, ReadBudget, Served};
use crate::object::{AuthenticatedObjects, ObjectId, ObjectLru, SharedSlice};

/// Distinct payloads a single wave may hold when no lengths are known.
pub const READ_WAVE_OBJECTS: usize = crate::object::batch::WAVE_OBJECTS;
/// Declared byte ceiling of one wave.
///
/// Both halves of the wave are enforced, not just the count: the objects a wave
/// demands are checked against [`cdc::MAXIMUM_CHUNK_BYTES`] as they are decoded,
/// and the bytes it serves are charged against this figure and refused when they
/// exceed it. A provider that hands back an oversized payload under a chunk role
/// is therefore refused at the wave boundary instead of being copied through,
/// which is what makes the object bound and the byte bound the same claim.
pub const READ_WAVE_BYTES: usize = READ_WAVE_OBJECTS * cdc::MAXIMUM_CHUNK_BYTES;
// A streaming call's canonical bytes are one wave of the largest chunks.
const _: () = assert!(
    ReadBudget::STREAM.bytes
        == READ_WAVE_OBJECTS * crate::file::mapping::chunk_canonical_len(cdc::MAXIMUM_CHUNK_BYTES)
);
/// Navigation pages one provider call names at most.
///
/// A walk holds fetched pages only for entries still on its stack, and its
/// stack holds about one page's entries per level, so what it holds is capped
/// by the tree's depth times a page's entries times `MAX_NODE_OBJECT_BYTES`.
pub const READ_NAVIGATION_WAVE: usize = 32;

/// Work performed by a logical read.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ReadCounters {
    /// Mapping pages read.
    pub nodes_read: u64,
    /// Navigation provider calls issued.
    pub node_batches_read: u64,
    /// Largest single navigation call.
    pub max_node_batch: u64,
    /// Distinct payload objects read.
    pub payload_ids_read: u64,
    /// Payload batch calls issued.
    pub payload_batches_read: u64,
    /// Largest single payload batch.
    pub max_payload_batch: u64,
    /// Payload bytes emitted to the sink.
    pub payload_bytes_read: u64,
    /// Payload length lookups asked (#272), answered or not.
    pub length_lookups: u64,
    /// Payload objects those lookups named.
    pub length_ids: u64,
    /// Most canonical bytes one payload call returned.
    pub max_payload_bytes: u64,
}

impl ReadCounters {
    /// Takes a batcher's payload calls.
    fn payload(&mut self, calls: BatchCounters) {
        self.payload_batches_read = calls.calls;
        self.payload_ids_read = calls.ids;
        self.max_payload_batch = calls.max_ids;
        self.length_lookups = calls.lookups;
        self.length_ids = calls.looked_up;
        self.max_payload_bytes = calls.max_bytes;
    }
}

/// One ordered payload demand: the slice of its object a read emits.
#[derive(Clone, Copy)]
struct Demand {
    source_offset: u32,
    length: u32,
}

/// Mapping pages one operation has already acquired, keyed by identity.
///
/// A page is navigation state, not payload: the same page reached again - by a
/// later range of one cursor, or by the pass that follows the one that read it -
/// is served from here, so the provider demand (and the `nodes_read` charge that
/// goes with it) happens once. The cache holds at most
/// [`READ_NAVIGATION_CACHE_PAGES`] and evicts the pages used least recently,
/// never one the current navigation call uses (#272). A page is held as the
/// body its provider answered, shared with the provider's own cache of it
/// (#393): a hit lends that body and copies nothing.
pub struct PageCache(ObjectLru<ObjectId, Arc<Vec<u8>>>);

impl Default for PageCache {
    fn default() -> Self {
        Self::new()
    }
}

impl PageCache {
    /// Cache bounded by the module's declared page ceiling.
    pub fn new() -> Self {
        Self(ObjectLru::new(READ_NAVIGATION_CACHE_PAGES))
    }

    /// The page `id`, if this cache holds it, now its most recently used.
    pub fn get(&mut self, id: ObjectId) -> Option<&[u8]> {
        self.0.touch(&id).map(|body| body.as_slice())
    }

    /// The page `id`, if this cache holds it, its recency unchanged.
    pub fn peek(&self, id: ObjectId) -> Option<&[u8]> {
        self.0.peek(&id).map(|body| body.as_slice())
    }

    /// The body of the page `id` this cache holds, shared with it, its
    /// recency unchanged.
    pub(crate) fn shared(&self, id: ObjectId) -> Option<Arc<Vec<u8>>> {
        self.0.peek(&id).cloned()
    }

    /// The body of the page `id` this cache holds, shared with it, now its
    /// most recently used, as [`Self::get`] makes it: a page one operation
    /// reaches again and again (the root a positional hint descends from)
    /// stays while later pages come and go (#393).
    pub fn shared_touch(&mut self, id: ObjectId) -> Option<Arc<Vec<u8>>> {
        self.0.touch(&id).cloned()
    }

    /// Holds one page, evicting the least recently used one when full.
    pub fn insert(&mut self, id: ObjectId, canonical: impl Into<Arc<Vec<u8>>>) {
        self.0.begin();
        self.0.admit(vec![(id, canonical.into())]);
    }
}

/// Pages one cursor may retain.
pub const READ_NAVIGATION_CACHE_PAGES: usize = 2 * READ_NAVIGATION_WAVE;
// A navigation call protects only its own pages, at most one wave, so the cache
// always admits all of them and `CachedPages::pages` finds each one after.
const _: () = assert!(READ_NAVIGATION_WAVE <= READ_NAVIGATION_CACHE_PAGES);

/// Mapping pages through a [`PageCache`]: hits are served from it, the misses
/// of one call are read in one provider call and kept in it. A read of its own
/// also takes the pages its provider keeps decoded, and leaves it those it
/// decodes (layerfs-project#412).
struct CachedPages<'a, 'r, 's> {
    reader: &'a dyn AuthenticatedObjects,
    scope: &'s TimingScope<'r, Active>,
    cache: &'a mut PageCache,
    decoded: Option<&'a DecodedPages>,
    counters: ReadCounters,
}

impl<'a, 'r, 's> CachedPages<'a, 'r, 's> {
    fn new(
        reader: &'a dyn AuthenticatedObjects,
        scope: &'s TimingScope<'r, Active>,
        cache: &'a mut PageCache,
    ) -> Self {
        Self {
            reader,
            scope,
            cache,
            decoded: None,
            counters: ReadCounters::default(),
        }
    }

    /// [`Self::new`] for a read whose `cache` no other pass reads from: a page
    /// the provider keeps decoded does not have to enter it.
    fn of_one_read(
        reader: &'a dyn AuthenticatedObjects,
        scope: &'s TimingScope<'r, Active>,
        cache: &'a mut PageCache,
    ) -> Self {
        Self {
            decoded: reader.decoded_pages(),
            ..Self::new(reader, scope, cache)
        }
    }

    /// Puts the navigation work done into a read's `counters`.
    fn charge(&self, counters: &mut ReadCounters) {
        counters.nodes_read = self.counters.nodes_read;
        counters.node_batches_read = self.counters.node_batches_read;
        counters.max_node_batch = self.counters.max_node_batch;
    }
}

impl PageSource for CachedPages<'_, '_, '_> {
    fn width(&self) -> usize {
        READ_NAVIGATION_WAVE
    }

    /// Only the pages read are charged. A call's hits are not evicted to make
    /// room for its misses.
    fn pages(&mut self, wanted: &[(ObjectId, bool)]) -> ContentResult<Vec<Arc<Vec<u8>>>> {
        self.cache.0.begin();
        let missing: Vec<ObjectId> = wanted
            .iter()
            .map(|(id, _)| *id)
            .filter(|id| self.cache.get(*id).is_none())
            .collect();
        if !missing.is_empty() {
            let values = self.reader.read_canonical_shared_batch_scoped(
                &missing,
                self.scope.child("mapping.navigate"),
            )?;
            if values.len() != missing.len() {
                return Err(ContentError::BatchCardinality {
                    requested: missing.len(),
                    returned: values.len(),
                });
            }
            let counters = &mut self.counters;
            counters.nodes_read = counters.nodes_read.saturating_add(missing.len() as u64);
            counters.node_batches_read = counters.node_batches_read.saturating_add(1);
            counters.max_node_batch = counters.max_node_batch.max(missing.len() as u64);
            self.cache
                .0
                .admit(missing.into_iter().zip(values).collect());
        }
        wanted
            .iter()
            .map(|(id, _)| self.cache.shared(*id).ok_or(ContentError::MissingObject))
            .collect()
    }

    fn decoded(&self) -> Option<&DecodedPages> {
        self.decoded
    }
}

enum Sink<'a> {
    Legacy(&'a mut dyn Write),
    Shared(&'a mut Vec<SharedSlice>),
}

/// The payload side of a read: its demands, batched, and the sink.
struct Wave<'a, 'r, 's> {
    scope: &'s TimingScope<'r, Active>,
    batcher: ObjectBatcher<'a, Demand>,
    emit: Emit<'a>,
}

impl<'a, 'r, 's> Wave<'a, 'r, 's> {
    fn new(
        reader: &'a dyn AuthenticatedObjects,
        sink: Sink<'a>,
        scope: &'s TimingScope<'r, Active>,
        budget: ReadBudget,
    ) -> Self {
        Self {
            scope,
            batcher: ObjectBatcher::new(reader, budget),
            emit: Emit {
                sink,
                payload_bytes_read: 0,
            },
        }
    }

    fn push(&mut self, id: ObjectId, source_offset: u32, length: u32) -> ContentResult<()> {
        let demand = Demand {
            source_offset,
            length,
        };
        self.batcher.push(id, demand, self.scope, &mut self.emit)
    }

    /// Serves every held demand and returns the read's payload counters.
    fn finish(mut self) -> ContentResult<ReadCounters> {
        self.batcher.finish(self.scope, &mut self.emit)?;
        let mut counters = ReadCounters::default();
        counters.payload(self.batcher.counters());
        counters.payload_bytes_read = self.emit.payload_bytes_read;
        Ok(counters)
    }
}

/// The sink side of a read: decodes each call's payloads and emits its
/// demands' slices in order.
struct Emit<'a> {
    sink: Sink<'a>,
    payload_bytes_read: u64,
}

impl Served<Demand> for Emit<'_> {
    fn serve(
        &mut self,
        objects: &[Arc<Vec<u8>>],
        demands: &[(usize, Demand)],
    ) -> ContentResult<()> {
        // Every demanded object is a CHUNK; its role decoder owns the role
        // check, and the call owns the size check: an oversized payload is
        // refused here rather than sliced, so `READ_WAVE_BYTES` is a bound on
        // bytes this read actually acquired.
        let mut payloads: Vec<&[u8]> = Vec::with_capacity(objects.len());
        let mut wave_bytes = 0_usize;
        for value in objects {
            let inner = crate::object::decode_bytes_object(value)?;
            let payload = decode_chunk_payload(inner)?;
            if payload.len() > cdc::MAXIMUM_CHUNK_BYTES {
                return Err(ContentError::ObjectLimitExceeded {
                    limit: cdc::MAXIMUM_CHUNK_BYTES,
                    actual: payload.len(),
                });
            }
            wave_bytes = wave_bytes.saturating_add(payload.len());
            payloads.push(payload);
        }
        if wave_bytes > READ_WAVE_BYTES {
            return Err(ContentError::ObjectLimitExceeded {
                limit: READ_WAVE_BYTES,
                actual: wave_bytes,
            });
        }
        for (index, demand) in demands {
            let payload = payloads
                .get(*index)
                .ok_or(ContentError::InvalidRecord("demand index"))?;
            let start = demand.source_offset as usize;
            let end = start
                .checked_add(demand.length as usize)
                .ok_or(ContentError::LengthOverflow)?;
            let slice = payload
                .get(start..end)
                .ok_or(ContentError::InvalidRecord("extent outside payload"))?;
            match &mut self.sink {
                Sink::Legacy(sink) => sink.write_all(slice).map_err(|_| ContentError::Io)?,
                Sink::Shared(output) => {
                    let body = objects
                        .get(*index)
                        .ok_or(ContentError::InvalidRecord("demand index"))?;
                    let at = body.len() - payload.len();
                    output.push(
                        SharedSlice::new(Arc::clone(body), at + start..at + end)
                            .ok_or(ContentError::InvalidRecord("extent outside payload"))?,
                    );
                }
            }
            self.payload_bytes_read = self.payload_bytes_read.saturating_add(slice.len() as u64);
        }
        Ok(())
    }
}

/// Reads a range of a chunked file, emitting bytes in logical order.
///
/// The file state's declared length and extent count are the root page's own
/// summary, and a read checks that the page it actually decoded agrees with them
/// before it traverses anything. The traversal is then checked against what it
/// emitted: a range is served exactly or refused, never partly served under an
/// Ok. Both checks are on bytes this read already acquired, so they add no read.
pub fn read_range(
    reader: &dyn AuthenticatedObjects,
    state: FileState,
    range: Range<u64>,
    sink: &mut dyn Write,
    scope: &TimingScope<'_, Active>,
) -> ContentResult<ReadCounters> {
    read_range_within(reader, state, range, sink, ReadBudget::STREAM, scope)
}

/// [`read_range`] within `budget`: [`ReadBudget::SMALL`] for a reader that
/// may stop before the range's end.
pub fn read_range_within(
    reader: &dyn AuthenticatedObjects,
    state: FileState,
    range: Range<u64>,
    sink: &mut dyn Write,
    budget: ReadBudget,
    scope: &TimingScope<'_, Active>,
) -> ContentResult<ReadCounters> {
    if range.start > range.end || range.end > state.logical_len {
        return Err(ContentError::InvalidRange {
            start: range.start,
            end: range.end,
            length: state.logical_len,
        });
    }
    if range.start == range.end {
        return Ok(ReadCounters::default());
    }
    let requested = range.end - range.start;
    let mut cache = PageCache::new();
    let mut pages = CachedPages::of_one_read(reader, scope, &mut cache);
    let mut wave = Wave::new(reader, Sink::Legacy(sink), scope, budget);
    push_range(
        &mut MappingWalk::new(state),
        &mut None,
        &range,
        range.end,
        &mut pages,
        &mut wave,
    )?;
    let mut counters = wave.finish()?;
    pages.charge(&mut counters);
    if counters.payload_bytes_read != requested {
        return Err(ContentError::InvalidRecord("mapping coverage"));
    }
    Ok(counters)
}

/// The same bounded read, retaining one shared slice per demanded range.
pub(crate) fn read_shared_range(
    reader: &dyn AuthenticatedObjects,
    state: FileState,
    range: Range<u64>,
    output: &mut Vec<SharedSlice>,
    scope: &TimingScope<'_, Active>,
) -> ContentResult<ReadCounters> {
    if range.start > range.end || range.end > state.logical_len {
        return Err(ContentError::InvalidRange {
            start: range.start,
            end: range.end,
            length: state.logical_len,
        });
    }
    if range.start == range.end {
        return Ok(ReadCounters::default());
    }
    let requested = range.end - range.start;
    let mut cache = PageCache::new();
    let mut pages = CachedPages::of_one_read(reader, scope, &mut cache);
    let mut wave = Wave::new(reader, Sink::Shared(output), scope, ReadBudget::STREAM);
    push_range(
        &mut MappingWalk::new(state),
        &mut None,
        &range,
        range.end,
        &mut pages,
        &mut wave,
    )?;
    let mut counters = wave.finish()?;
    pages.charge(&mut counters);
    if counters.payload_bytes_read != requested {
        return Err(ContentError::InvalidRecord("mapping coverage"));
    }
    Ok(counters)
}

/// Ordered reader of ascending ranges of one chunked file.
///
/// Each range is served as [`read_range`] serves it, but by one walk for the
/// whole sequence: a range resumes where the previous one stopped, so a mapping
/// page two ranges share is demanded once and a caller reading R retained runs
/// pays for the union of their paths rather than R paths. Ranges must be
/// ascending and inside the file, and each one is served exactly or refused -
/// never partly served under an `Ok`. A cursor that refused a range is done.
pub struct RangeCursor<'a, 'r, 's> {
    reader: &'a dyn AuthenticatedObjects,
    state: FileState,
    scope: &'s TimingScope<'r, Active>,
    counters: ReadCounters,
    /// Position the range before the active one ended at.
    segment_start: u64,
    walk: MappingWalk,
    /// The extent the previous range ended inside, or before.
    held: Option<(u64, u64, ExtentSlice)>,
    /// How far mapping pages may be fetched ahead of a range's end.
    ahead: u64,
}

impl<'a, 'r, 's> RangeCursor<'a, 'r, 's> {
    /// Opens a cursor over `state`, memoizing its pages in `pages`.
    ///
    /// The cache is the caller's, so a cursor can be handed the pages an earlier
    /// pass of the same operation acquired and can leave its own for the pass that
    /// follows it.
    pub fn new(
        reader: &'a dyn AuthenticatedObjects,
        state: FileState,
        pages: &mut PageCache,
        scope: &'s TimingScope<'r, Active>,
    ) -> ContentResult<Self> {
        let _ = pages;
        Ok(Self {
            reader,
            state,
            scope,
            counters: ReadCounters::default(),
            segment_start: 0,
            walk: MappingWalk::new(state),
            held: None,
            ahead: 0,
        })
    }

    /// Lets later ranges fetch mapping pages ahead up to `until`, not only up
    /// to their own end, for a caller that reads on to there. A page fetched
    /// ahead waits until the walk reaches it; no payload is read ahead.
    pub fn read_ahead_to(&mut self, until: u64) {
        self.ahead = until;
    }

    /// Reads the next range, appending it to `sink`.
    ///
    /// The range must start at or after the previous one's end. The sink is a
    /// parameter rather than a field so the caller can read what it has collected
    /// between two ranges without the cursor holding a borrow across both.
    pub fn read_segment(
        &mut self,
        range: Range<u64>,
        sink: &mut dyn Write,
        pages: &mut PageCache,
    ) -> ContentResult<ReadCounters> {
        if range.start > range.end
            || range.end > self.state.logical_len
            || range.start < self.segment_start
        {
            return Err(ContentError::InvalidRange {
                start: range.start,
                end: range.end,
                length: self.state.logical_len,
            });
        }
        self.segment_start = range.end;
        if range.start == range.end {
            return Ok(self.counters);
        }
        let requested = range.end - range.start;
        let mut source = CachedPages::new(self.reader, self.scope, pages);
        let mut wave = Wave::new(
            self.reader,
            Sink::Legacy(sink),
            self.scope,
            ReadBudget::STREAM,
        );
        let ahead = range.end.max(self.ahead);
        push_range(
            &mut self.walk,
            &mut self.held,
            &range,
            ahead,
            &mut source,
            &mut wave,
        )?;
        let mut segment = wave.finish()?;
        source.charge(&mut segment);
        if segment.payload_bytes_read != requested {
            return Err(ContentError::InvalidRecord("mapping coverage"));
        }
        merge(&mut self.counters, segment);
        Ok(self.counters)
    }
}

/// One forward reader of a chunked file, kept between reads (#413).
///
/// [`read_range`] descends from the root for each range. A caller that serves
/// one sequential stream in many reads (a kernel's windows of one file) keeps
/// a `ReadStream` between them instead: each read resumes the walk where the
/// previous one stopped, so the stream acquires and decodes each mapping page
/// on its way once, not once per read. Payloads are demanded per read, exactly
/// as [`read_range`] demands them, and each range is served exactly or
/// refused. Between reads the stream holds only the walk: its pending subtrees
/// (at most the tree's depth times a page's entries) and the extents left of
/// one decoded leaf. Pages fetched ahead that the walk has not reached, and
/// the read's page cache ([`READ_NAVIGATION_CACHE_PAGES`]), are dropped at the
/// end of each read, so it keeps no page bytes. A stream that
/// refused a range is done; its caller drops it.
pub struct ReadStream {
    state: FileState,
    walk: MappingWalk,
    /// The extent the previous read ended inside, or before.
    held: Option<(u64, u64, ExtentSlice)>,
    /// Where the previous read ended.
    next: u64,
}

impl ReadStream {
    /// A stream from the first extent of `state`. Reads nothing.
    pub fn new(state: FileState) -> Self {
        Self {
            state,
            walk: MappingWalk::new(state),
            held: None,
            next: 0,
        }
    }

    /// The file this stream reads.
    pub const fn state(&self) -> FileState {
        self.state
    }

    /// Where the previous read ended; the next read starts here or later.
    pub const fn next(&self) -> u64 {
        self.next
    }

    /// Reads `range`, appending it to `sink`, as [`read_range`] reads it. The
    /// range must lie inside the file and start at or after [`Self::next`].
    pub fn read(
        &mut self,
        reader: &dyn AuthenticatedObjects,
        range: Range<u64>,
        sink: &mut dyn Write,
        scope: &TimingScope<'_, Active>,
    ) -> ContentResult<ReadCounters> {
        self.advance(reader, range, Sink::Legacy(sink), scope)
    }

    /// [`Self::read`] as shared bodies (#393): one slice per demanded chunk
    /// range, appended to `output` in order.
    pub fn read_shared(
        &mut self,
        reader: &dyn AuthenticatedObjects,
        range: Range<u64>,
        output: &mut Vec<SharedSlice>,
        scope: &TimingScope<'_, Active>,
    ) -> ContentResult<ReadCounters> {
        self.advance(reader, range, Sink::Shared(output), scope)
    }

    fn advance<'a>(
        &mut self,
        reader: &'a dyn AuthenticatedObjects,
        range: Range<u64>,
        sink: Sink<'a>,
        scope: &TimingScope<'_, Active>,
    ) -> ContentResult<ReadCounters> {
        if range.start > range.end || range.end > self.state.logical_len || range.start < self.next
        {
            return Err(ContentError::InvalidRange {
                start: range.start,
                end: range.end,
                length: self.state.logical_len,
            });
        }
        self.next = range.end;
        if range.start == range.end {
            return Ok(ReadCounters::default());
        }
        let requested = range.end - range.start;
        let mut cache = PageCache::new();
        let mut pages = CachedPages::of_one_read(reader, scope, &mut cache);
        let mut wave = Wave::new(reader, sink, scope, ReadBudget::STREAM);
        let pushed = push_range(
            &mut self.walk,
            &mut self.held,
            &range,
            range.end,
            &mut pages,
            &mut wave,
        );
        self.walk.shed();
        pushed?;
        let mut counters = wave.finish()?;
        pages.charge(&mut counters);
        if counters.payload_bytes_read != requested {
            return Err(ContentError::InvalidRecord("mapping coverage"));
        }
        Ok(counters)
    }
}

/// Adds one traversal's work to a cursor's running totals.
fn merge(total: &mut ReadCounters, wave: ReadCounters) {
    total.nodes_read = total.nodes_read.saturating_add(wave.nodes_read);
    total.node_batches_read = total
        .node_batches_read
        .saturating_add(wave.node_batches_read);
    total.max_node_batch = total.max_node_batch.max(wave.max_node_batch);
    total.payload_ids_read = total.payload_ids_read.saturating_add(wave.payload_ids_read);
    total.payload_batches_read = total
        .payload_batches_read
        .saturating_add(wave.payload_batches_read);
    total.max_payload_batch = total.max_payload_batch.max(wave.max_payload_batch);
    total.payload_bytes_read = total
        .payload_bytes_read
        .saturating_add(wave.payload_bytes_read);
    total.length_lookups = total.length_lookups.saturating_add(wave.length_lookups);
    total.length_ids = total.length_ids.saturating_add(wave.length_ids);
    total.max_payload_bytes = total.max_payload_bytes.max(wave.max_payload_bytes);
}

/// Pushes the demands of `range`, walking on from `held`: the extent an earlier
/// range of the same walk stopped inside or before. The walk stops at the extent
/// that reaches the range's end; pages are fetched ahead up to `ahead`.
fn push_range(
    walk: &mut MappingWalk,
    held: &mut Option<(u64, u64, ExtentSlice)>,
    range: &Range<u64>,
    ahead: u64,
    pages: &mut CachedPages<'_, '_, '_>,
    wave: &mut Wave<'_, '_, '_>,
) -> ContentResult<()> {
    loop {
        let next = match held.take() {
            Some(extent) => Some(extent),
            None => walk.next_past(range.start, ahead, pages)?,
        };
        let Some((from, to, extent)) = next else {
            return Ok(());
        };
        if from >= range.end {
            *held = Some((from, to, extent));
            return Ok(());
        }
        push_extent(extent, from..to, range, wave)?;
        if to >= range.end {
            *held = (to > range.end).then_some((from, to, extent));
            return Ok(());
        }
    }
}

fn push_extent(
    extent: ExtentSlice,
    at: Range<u64>,
    range: &Range<u64>,
    wave: &mut Wave<'_, '_, '_>,
) -> ContentResult<()> {
    if at.end <= range.start || at.start >= range.end {
        return Ok(());
    }
    let local_start = range.start.max(at.start) - at.start;
    let local_end = range.end.min(at.end) - at.start;
    let source = u64::from(extent.source_offset())
        .checked_add(local_start)
        .ok_or(ContentError::LengthOverflow)?;
    let length = local_end - local_start;
    if length == 0 {
        return Err(ContentError::InvalidRecord("empty extent demand"));
    }
    let source_offset = u32::try_from(source).map_err(|_| ContentError::LengthOverflow)?;
    let demand_length = u32::try_from(length).map_err(|_| ContentError::LengthOverflow)?;
    wave.push(extent.payload_object_id(), source_offset, demand_length)
}
