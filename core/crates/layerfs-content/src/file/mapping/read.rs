//! Bounded extent traversal and ordered payload demand.
//!
//! Navigation is batched by level: every mapping page the requested range can
//! reach at one level is demanded in one provider call, so a read issues one
//! navigation call per bounded level wave instead of one point call per visited
//! page. Payload demands go through an [`ObjectBatcher`] (#272): a lookahead of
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
//! instead of calling [`read_range`] once per range. The cursor keeps the mapping
//! pages it has already acquired, so a page shared by several ranges is demanded
//! once for the whole sequence instead of once per range; every other part of the
//! traversal is the bounded one above, unchanged.

use std::io::Write;
use std::ops::Range;

use layerfs_telemetry::timer::{Active, TimingScope};

use crate::error::{ContentError, ContentResult};
use crate::file::cdc;
use crate::file::mapping::codec::{decode_chunk_payload, decode_node_with_context};
use crate::file::mapping::node::{ExtentNode, ExtentSlice, FileState};
use crate::object::batch::{BatchCounters, ObjectBatcher, ReadBudget, Served};
use crate::object::{AuthenticatedObjects, ObjectId};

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
/// Navigation pages one level wave may hold at once.
///
/// A level is demanded in waves of this many pages, so the pages themselves are
/// capped at READ_NAVIGATION_WAVE * MAX_NODE_OBJECT_BYTES. The frontier retains
/// one 56-byte entry per mapping node the range still has to reach at the next
/// level; the same read visits those nodes and pays for them either way.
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

/// One mapping node the traversal has still to reach.
struct Frontier {
    id: ObjectId,
    root: bool,
    level: u8,
    origin: u64,
    expected_root: Option<(u64, u64)>,
}

/// Mapping pages one operation has already acquired, keyed by identity.
///
/// A page is navigation state, not payload: the same page reached again - by a
/// later range of one cursor, or by the pass that follows the one that read it -
/// is served from here, so the provider demand (and the `nodes_read` charge that
/// goes with it) happens once. The cache is bounded by
/// [`READ_NAVIGATION_CACHE_PAGES`]. On overflow a navigation wave preserves its
/// active hits and releases all other cached pages, keeping retained pages
/// inside a declared ceiling.
#[derive(Default)]
pub struct PageCache {
    pages: std::collections::HashMap<(ObjectId, bool), Vec<u8>>,
    /// Pages this cache refuses to exceed before it empties wholesale.
    limit: usize,
}

impl PageCache {
    /// Cache bounded by the module's declared page ceiling.
    pub fn new() -> Self {
        Self::bounded(READ_NAVIGATION_CACHE_PAGES)
    }

    /// Cache bounded by `limit` pages.
    pub fn bounded(limit: usize) -> Self {
        Self {
            pages: std::collections::HashMap::new(),
            limit: limit.max(1),
        }
    }

    /// The page `id` decoded under `root` context, if this cache holds it.
    pub fn get(&self, id: ObjectId, root: bool) -> Option<&[u8]> {
        self.pages.get(&(id, root)).map(Vec::as_slice)
    }

    /// Holds one page.
    ///
    /// The bound is enforced before a batch is inserted. A page this call
    /// has just been handed must stay readable by the pass about to use it.
    pub fn insert(&mut self, id: ObjectId, root: bool, canonical: Vec<u8>) {
        self.pages.insert((id, root), canonical);
    }

    /// Empties the cache when `incoming` more pages would exceed the bound.
    ///
    /// Use this when none of the existing pages are needed by the active read.
    pub fn make_room_for(&mut self, incoming: usize) {
        if self.pages.len() + incoming > self.limit {
            self.pages.clear();
        }
    }

    fn make_room_for_wave(&mut self, incoming: usize, wanted: &[(ObjectId, bool)]) {
        if self.pages.len() + incoming > self.limit {
            self.pages.retain(|key, _| wanted.contains(key));
        }
    }

    /// True when the cache holds nothing.
    pub fn is_empty(&self) -> bool {
        self.pages.is_empty()
    }
}

/// Pages one cursor may retain.
pub const READ_NAVIGATION_CACHE_PAGES: usize = 2 * READ_NAVIGATION_WAVE;

struct Wave<'a, 'r, 's> {
    reader: &'a dyn AuthenticatedObjects,
    scope: &'s TimingScope<'r, Active>,
    cache: &'a mut PageCache,
    batcher: ObjectBatcher<'a, Demand>,
    emit: Emit<'a>,
    counters: ReadCounters,
}

impl<'a, 'r, 's> Wave<'a, 'r, 's> {
    fn new(
        reader: &'a dyn AuthenticatedObjects,
        sink: &'a mut dyn Write,
        scope: &'s TimingScope<'r, Active>,
        cache: &'a mut PageCache,
        budget: ReadBudget,
    ) -> Self {
        Self {
            reader,
            scope,
            cache,
            batcher: ObjectBatcher::new(reader, budget),
            emit: Emit {
                sink,
                payload_bytes_read: 0,
            },
            counters: ReadCounters::default(),
        }
    }

    /// Acquires one level's pages, serving what the cache already holds.
    ///
    /// The returned pages are in demand order; each is either a cache hit or a
    /// page this call read, and only the read ones are charged - the same order
    /// and the same grouping one uncached navigation wave produces. A page is
    /// cached as it is decoded, so a later range of the same cursor never asks
    /// the provider for it again while it remains cached. Overflow releases
    /// pages outside the active wave.
    fn pages(&mut self, nodes: &[&Frontier]) -> ContentResult<Vec<Vec<u8>>> {
        let mut wanted: Vec<(ObjectId, bool)> = Vec::new();
        for node in nodes {
            let key = (node.id, node.root);
            if !wanted.contains(&key) {
                wanted.push(key);
            }
        }
        let mut missing: Vec<(ObjectId, bool)> = Vec::new();
        for key in &wanted {
            if self.cache.get(key.0, key.1).is_none() {
                missing.push(*key);
            }
        }
        if !missing.is_empty() {
            self.cache.make_room_for_wave(missing.len(), &wanted);
            let ids: Vec<ObjectId> = missing.iter().map(|(id, _)| *id).collect();
            let values = self
                .reader
                .read_canonical_batch_scoped(&ids, self.scope.child("mapping.navigate"))?;
            if values.len() != ids.len() {
                return Err(ContentError::BatchCardinality {
                    requested: ids.len(),
                    returned: values.len(),
                });
            }
            for (index, key) in missing.iter().enumerate() {
                self.cache.insert(key.0, key.1, values[index].clone());
            }
            self.counters.nodes_read = self.counters.nodes_read.saturating_add(ids.len() as u64);
            self.counters.node_batches_read = self.counters.node_batches_read.saturating_add(1);
            self.counters.max_node_batch = self.counters.max_node_batch.max(ids.len() as u64);
        }
        nodes
            .iter()
            .map(|node| {
                self.cache
                    .get(node.id, node.root)
                    .map(<[u8]>::to_vec)
                    .ok_or(ContentError::MissingObject)
            })
            .collect()
    }

    fn push(&mut self, id: ObjectId, source_offset: u32, length: u32) -> ContentResult<()> {
        let demand = Demand {
            source_offset,
            length,
        };
        self.batcher.push(id, demand, self.scope, &mut self.emit)
    }

    /// Serves every held demand and returns the read's counters.
    fn finish(mut self) -> ContentResult<ReadCounters> {
        self.batcher.finish(self.scope, &mut self.emit)?;
        self.counters.payload(self.batcher.counters());
        self.counters.payload_bytes_read = self.emit.payload_bytes_read;
        Ok(self.counters)
    }
}

/// The sink side of a read: decodes each call's payloads and emits its
/// demands' slices in order.
struct Emit<'a> {
    sink: &'a mut dyn Write,
    payload_bytes_read: u64,
}

impl Served<Demand> for Emit<'_> {
    fn serve(&mut self, objects: &[Vec<u8>], demands: &[(usize, Demand)]) -> ContentResult<()> {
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
            self.sink.write_all(slice).map_err(|_| ContentError::Io)?;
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
    let mut wave = Wave::new(reader, sink, scope, &mut cache, budget);
    traverse(state, &range, &mut wave)?;
    let counters = wave.finish()?;
    if counters.payload_bytes_read != requested {
        return Err(ContentError::InvalidRecord("mapping coverage"));
    }
    Ok(counters)
}

/// Ordered reader of ascending ranges of one chunked file.
///
/// Each range is served by the same bounded traversal [`read_range`] uses, but the
/// pages that traversal acquires are retained: a mapping page two ranges share is
/// demanded once for the whole sequence instead of once per range, so a caller
/// reading R retained runs pays for the union of their paths rather than R paths.
/// Ranges must be ascending and inside the file, and each one is served exactly or
/// refused - never partly served under an `Ok`.
pub struct RangeCursor<'a, 'r, 's> {
    reader: &'a dyn AuthenticatedObjects,
    state: FileState,
    scope: &'s TimingScope<'r, Active>,
    counters: ReadCounters,
    /// Position the range before the active one ended at.
    segment_start: u64,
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
        })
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
        let mut wave = Wave::new(self.reader, sink, self.scope, pages, ReadBudget::STREAM);
        traverse(self.state, &range, &mut wave)?;
        let segment = wave.finish()?;
        if segment.payload_bytes_read != requested {
            return Err(ContentError::InvalidRecord("mapping coverage"));
        }
        merge(&mut self.counters, segment);
        Ok(self.counters)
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

/// Walks the mapping tree one level per bounded navigation wave.
///
/// The recursion the previous form used is unrolled into a frontier so that one
/// level's demands become one grouped call: the frontier holds the nodes still to
/// reach, in logical order, and each wave of at most READ_NAVIGATION_WAVE pages is
/// acquired, decoded and released before the next. A child whose subtree starts
/// at or after range.end is never demanded - that is where the recursive form
/// stopped descending - and neither is any node after it, because the frontier is
/// in logical order. Every comparison is in absolute file offsets: a page's child
/// summaries are cumulative from the page's own start, so each is rebased on the
/// frontier's origin before it is compared with the range.
fn traverse(
    state: FileState,
    range: &Range<u64>,
    wave: &mut Wave<'_, '_, '_>,
) -> ContentResult<()> {
    let mut level = vec![Frontier {
        id: state.mapping_root,
        root: true,
        level: state.tree_level,
        origin: 0,
        expected_root: Some((state.logical_len, state.extent_count)),
    }];
    let mut depth = 0_u8;
    while !level.is_empty() {
        if depth > crate::file::mapping::node::MAX_LEVEL {
            return Err(ContentError::MappingDepthExceeded);
        }
        depth = depth.saturating_add(1);
        let mut next: Vec<Frontier> = Vec::new();
        let mut finished = false;
        for chunk in level.chunks(READ_NAVIGATION_WAVE) {
            let nodes: Vec<&Frontier> = chunk.iter().collect();
            let pages = wave.pages(&nodes)?;
            for (node, canonical) in chunk.iter().zip(pages.iter()) {
                let page = decode_node_with_context(canonical, node.root)?;
                if page.level() != node.level {
                    return Err(ContentError::InvalidRecord("mapping level"));
                }
                if let Some((logical_len, extent_count)) = node.expected_root {
                    if page.logical_len() != logical_len || page.extent_count() != extent_count {
                        return Err(ContentError::InvalidRecord("mapping coverage"));
                    }
                }
                match page {
                    ExtentNode::Leaf { extents, .. } => {
                        let mut position = node.origin;
                        for extent in extents {
                            position = push_extent(extent, position, range, wave)?;
                        }
                    }
                    ExtentNode::Branch { children, .. } => {
                        let child_level = node
                            .level
                            .checked_sub(1)
                            .ok_or(ContentError::MappingDepthExceeded)?;
                        let mut previous = node.origin;
                        for child in children {
                            // A child's cumulative end is cumulative within *this*
                            // page, so it is relative to the page's own origin while
                            // the range and the frontier carry absolute offsets. A
                            // page whose origin is zero - the root, and every page of
                            // a one-level tree - hides the difference; a non-root
                            // branch of a deeper tree does not, and reading it through
                            // the relative value prunes children the range covers.
                            let end = node
                                .origin
                                .checked_add(child.cumulative_logical_end)
                                .ok_or(ContentError::LengthOverflow)?;
                            if end <= range.start {
                                previous = end;
                                continue;
                            }
                            if previous >= range.end {
                                finished = true;
                                break;
                            }
                            next.push(Frontier {
                                id: child.child_object_id,
                                root: false,
                                level: child_level,
                                origin: previous,
                                expected_root: None,
                            });
                            previous = end;
                        }
                    }
                }
                if finished {
                    break;
                }
            }
            if finished {
                break;
            }
        }
        level = next;
    }
    Ok(())
}

fn push_extent(
    extent: ExtentSlice,
    position: u64,
    range: &Range<u64>,
    wave: &mut Wave<'_, '_, '_>,
) -> ContentResult<u64> {
    let end = position
        .checked_add(u64::from(extent.logical_length()))
        .ok_or(ContentError::LengthOverflow)?;
    if end <= range.start || position >= range.end {
        return Ok(end);
    }
    let local_start = range.start.max(position) - position;
    let local_end = range.end.min(end) - position;
    let source = u64::from(extent.source_offset())
        .checked_add(local_start)
        .ok_or(ContentError::LengthOverflow)?;
    let length = local_end - local_start;
    if length == 0 {
        return Err(ContentError::InvalidRecord("empty extent demand"));
    }
    let source_offset = u32::try_from(source).map_err(|_| ContentError::LengthOverflow)?;
    let demand_length = u32::try_from(length).map_err(|_| ContentError::LengthOverflow)?;
    wave.push(extent.payload_object_id(), source_offset, demand_length)?;
    Ok(end)
}
