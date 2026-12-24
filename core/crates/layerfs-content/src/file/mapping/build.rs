//! Streaming construction of the extent tree.
//!
//! Chunks and retained slices are offered to one owned, decoded, unfinished
//! builder. Full pages are sealed as soon as they can no longer change, and the
//! file state is emitted last from facts already established. Only unfinished
//! boundary pages are retained, so construction - and an edit - never holds the
//! whole mapping. The same builder serves complete-file construction and known
//! edits, so both produce the identical canonical partition for identical
//! extents.

use std::io::Read;

use crate::error::{ContentError, ContentResult};
use crate::file::cdc::FastCdc;
use crate::file::mapping::codec::{
    encode_chunk_object, encode_file_state, encode_node, profile_id,
};
use crate::file::mapping::node::{
    ChildDescriptor, ExtentNode, ExtentSlice, FileState, NodeSummary, MAX_ENTRIES, MAX_LEVEL,
};
use crate::object::{
    AdvisoryPredecessors, FinalizedConsumer, FinalizedObject, ObjectId, ObjectRole,
    PredecessorProvenance,
};
use crate::policy::ConstructionCapacities;

use super::hints::PageHints;
use super::predecessor::PredecessorCursor;

/// Facts established while building; no root reread is required afterwards.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MappingBuild {
    /// Mapping root, or `None` when the input produced no extents at all.
    pub root: Option<NodeSummary>,
    /// Logical bytes scanned.
    pub logical_len: u64,
    /// Extents in the tree.
    pub extent_count: u64,
    /// Level of the mapping root.
    pub tree_level: u8,
    /// Chunk objects emitted.
    pub chunks: u64,
    /// Largest number of decoded entries the builder held at once.
    pub peak_pending: usize,
    /// Mapping pages emitted.
    pub nodes: u64,
}

pub(super) enum Pending {
    Extents(Vec<ExtentSlice>),
    Children(Vec<NodeSummary>),
}

impl Pending {
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Extents(entries) => entries.len(),
            Self::Children(entries) => entries.len(),
        }
    }
}

/// One owned decoded unfinished builder.
///
/// It holds only boundary pages: a level is flushed as soon as it can no longer
/// change, so the retained entry count is bounded by the height and the page
/// capacity rather than by the file length or the number of edits.
pub struct ExtentBuilder {
    pub(super) levels: Vec<Pending>,
    pub(super) flush_at: usize,
    pub(super) build: MappingBuild,
    peak_pending: usize,
    /// Pages of an earlier version of the file, offered positionally as each
    /// emitted page's advisory delta base (#92). Never part of an identity.
    hints: Option<PageHints>,
    /// Logical bytes of the pages already emitted at each level, which is the
    /// start of the next page that level emits: a level's pages leave the
    /// builder in logical order.
    pub(super) starts: Vec<u64>,
}

impl ExtentBuilder {
    /// Empty builder under the declared capacities.
    pub fn new(capacities: &ConstructionCapacities) -> Self {
        let flush_at = capacities.stream_flush_entries.max(MAX_ENTRIES + 1);
        Self {
            levels: vec![Pending::Extents(Vec::with_capacity(flush_at + 1))],
            flush_at,
            build: MappingBuild::default(),
            peak_pending: 0,
            hints: None,
            starts: Vec::new(),
        }
    }

    /// Offers every page this builder emits the page of `hints` at the same
    /// level and logical start as its advisory delta base (#92). The emitted
    /// canonical pages are unchanged.
    pub(crate) fn set_page_hints(&mut self, hints: PageHints) {
        self.hints = Some(hints);
    }

    /// Advances `level`'s emitted extent by `pages` pages of `bytes` each and
    /// returns the start of the first of them.
    pub(super) fn advance(&mut self, level: usize, pages: u64, bytes: u64) -> ContentResult<u64> {
        while self.starts.len() <= level {
            self.starts.push(0);
        }
        let start = self.starts[level];
        let span = pages
            .checked_mul(bytes)
            .ok_or(ContentError::LengthOverflow)?;
        self.starts[level] = add(start, span)?;
        Ok(start)
    }

    /// Logical bytes offered so far.
    pub const fn logical_len(&self) -> u64 {
        self.build.logical_len
    }

    /// Extents offered so far.
    pub const fn extent_count(&self) -> u64 {
        self.build.extent_count
    }

    /// Chunk objects emitted so far.
    pub const fn chunks(&self) -> u64 {
        self.build.chunks
    }

    /// Mapping pages emitted so far.
    pub const fn nodes(&self) -> u64 {
        self.build.nodes
    }

    /// Largest number of decoded entries held at once.
    pub const fn peak_pending(&self) -> usize {
        self.peak_pending
    }

    /// Entries currently retained before their page is sealed.
    pub fn pending_entries(&self) -> usize {
        self.levels.iter().map(Pending::len).sum()
    }

    /// Encodes `raw` into one chunk object and appends it as an extent.
    ///
    /// `predecessor` is the retained payload this run continues, when the caller
    /// knows one. It is advisory only: C2 decides whether the hint is acquired and
    /// worth encoding against.
    pub fn push_chunk(
        &mut self,
        raw: &[u8],
        predecessor: Option<ObjectId>,
        consumer: &mut dyn FinalizedConsumer,
    ) -> ContentResult<ObjectId> {
        let provenance = PredecessorProvenance::UnchangedPrefix;
        self.push_chunk_hinted(raw, provenance, &mut |_, _, _| Ok(predecessor), consumer)
    }

    /// [`Self::push_chunk`] whose advisory predecessor `hint` chooses from the
    /// chunk's logical start in this build, its length and its own identity.
    pub(crate) fn push_chunk_hinted(
        &mut self,
        raw: &[u8],
        provenance: PredecessorProvenance,
        hint: &mut dyn FnMut(u64, u64, ObjectId) -> ContentResult<Option<ObjectId>>,
        consumer: &mut dyn FinalizedConsumer,
    ) -> ContentResult<ObjectId> {
        let mut object = FinalizedObject::new(ObjectRole::Chunk, encode_chunk_object(raw)?)?;
        let id = object.id();
        if let Some(predecessor) = hint(self.build.logical_len, raw.len() as u64, id)? {
            let mut predecessors = AdvisoryPredecessors::new();
            predecessors.push(predecessor, provenance)?;
            object = object.with_predecessors(predecessors);
        }
        consumer.accept(object)?;
        self.build.chunks = add(self.build.chunks, 1)?;
        self.push_extent(ExtentSlice::new(id, 0, raw.len() as u32)?, consumer)?;
        Ok(id)
    }

    /// Appends one retained slice of an already-stored payload.
    ///
    /// Two contiguous slices of the same payload are merged, because the canonical
    /// extent partition forbids that pair: a deletion inside one chunk would
    /// otherwise produce a page whose identity depends on how the caller split its
    /// edits.
    pub fn push_extent(
        &mut self,
        extent: ExtentSlice,
        consumer: &mut dyn FinalizedConsumer,
    ) -> ContentResult<()> {
        let _ = &consumer;
        self.build.logical_len = add(self.build.logical_len, u64::from(extent.logical_length()))?;
        match &mut self.levels[0] {
            Pending::Extents(extents) => match extents
                .last()
                .copied()
                .and_then(|previous| crate::file::edit::coalesce_adjacent(previous, extent))
            {
                Some(merged) => {
                    if let Some(last) = extents.last_mut() {
                        *last = merged;
                    }
                }
                None => extents.push(extent),
            },
            Pending::Children(_) => return Err(ContentError::InvalidRecord("builder level zero")),
        }
        self.note_pending();
        self.flush_streaming(consumer, 0)
    }

    pub(super) fn note_pending(&mut self) {
        let pending = self.pending_entries();
        if pending > self.peak_pending {
            self.peak_pending = pending;
        }
    }

    /// Completes the tree, emitting every remaining page child before parent.
    pub fn finish(mut self, consumer: &mut dyn FinalizedConsumer) -> ContentResult<MappingBuild> {
        if self.build.logical_len == 0 {
            self.build.peak_pending = self.peak_pending;
            return Ok(self.build);
        }
        let root = self.finish_levels(consumer)?;
        self.build.root = Some(root);
        self.build.extent_count = root.extents;
        self.build.tree_level = root.level;
        self.build.peak_pending = self.peak_pending;
        Ok(self.build)
    }

    /// Flushes every level that is over the streaming bound, lowest first.
    ///
    /// A flush removes `MAX_ENTRIES` entries from one level and adds one to the
    /// level above, so the cascade continues upward for exactly as long as some
    /// level exceeds the bound: no level accumulates entries for the length of the
    /// stream, and the retained entry count stays a function of the height and the
    /// page capacity rather than of the file. The canonical partition is untouched:
    /// a flush emits a full page and `finish_levels` still partitions whatever
    /// remains, including the half-partition of an exactly-overfull level.
    pub(super) fn flush_streaming(
        &mut self,
        consumer: &mut dyn FinalizedConsumer,
        level: usize,
    ) -> ContentResult<()> {
        let mut current = level;
        while self.levels[current].len() > self.flush_at {
            // A streaming flush emits a full page that a higher level will hold,
            // so it is never the tree's root page.
            let summary = self.emit_prefix(consumer, current, MAX_ENTRIES, false)?;
            self.push_summary(current + 1, summary)?;
            if self.levels[current].len() <= self.flush_at {
                // This level is under its bound again; only the one above can have
                // been pushed over it.
                current += 1;
                if current > usize::from(MAX_LEVEL) {
                    return Err(ContentError::MappingDepthExceeded);
                }
            }
        }
        Ok(())
    }

    fn finish_levels(
        &mut self,
        consumer: &mut dyn FinalizedConsumer,
    ) -> ContentResult<NodeSummary> {
        let mut level = 0;
        loop {
            let higher_nonempty = self
                .levels
                .iter()
                .skip(level + 1)
                .any(|pending| pending.len() != 0);
            let len = self.levels[level].len();
            if !higher_nonempty && len <= MAX_ENTRIES {
                if level > 0 && len == 1 {
                    if let Pending::Children(children) = &self.levels[level] {
                        return Ok(children[0]);
                    }
                }
                return self.emit_prefix(consumer, level, len, true);
            }
            if len != 0 {
                let first = if len > MAX_ENTRIES { len / 2 } else { len };
                let summary = self.emit_prefix(consumer, level, first, false)?;
                self.push_summary(level + 1, summary)?;
                continue;
            }
            level += 1;
            if level >= self.levels.len() {
                return Err(ContentError::InvalidRecord("empty rope builder"));
            }
        }
    }

    fn emit_prefix(
        &mut self,
        consumer: &mut dyn FinalizedConsumer,
        level: usize,
        count: usize,
        root: bool,
    ) -> ContentResult<NodeSummary> {
        let node = match &mut self.levels[level] {
            Pending::Extents(entries) => {
                let entries: Vec<ExtentSlice> = entries.drain(..count).collect();
                let bytes = entries.iter().try_fold(0_u64, |sum, entry| {
                    add(sum, u64::from(entry.logical_length()))
                })?;
                ExtentNode::Leaf {
                    subtree_logical_bytes: bytes,
                    extents: entries,
                }
            }
            Pending::Children(entries) => {
                let entries: Vec<NodeSummary> = entries.drain(..count).collect();
                let mut bytes = 0_u64;
                let mut extents = 0_u64;
                let children = entries
                    .iter()
                    .map(|entry| {
                        bytes = add(bytes, entry.bytes)?;
                        extents = add(extents, entry.extents)?;
                        Ok(ChildDescriptor {
                            cumulative_logical_end: bytes,
                            cumulative_extent_end: extents,
                            child_object_id: entry.id,
                        })
                    })
                    .collect::<ContentResult<Vec<_>>>()?;
                ExtentNode::Branch {
                    level: level as u8,
                    subtree_logical_bytes: bytes,
                    subtree_extent_count: extents,
                    children,
                }
            }
        };
        let start = self.advance(level, 1, node.logical_len())?;
        let hint = self
            .hints
            .as_ref()
            .and_then(|hints| hints.at(level as u8, start));
        emit_node(consumer, &node, &mut self.build, root, hint)
    }

    fn push_summary(&mut self, level: usize, summary: NodeSummary) -> ContentResult<()> {
        if usize::from(summary.level) + 1 != level {
            return Err(ContentError::InvalidRecord("rope builder level"));
        }
        while self.levels.len() <= level {
            self.levels
                .push(Pending::Children(Vec::with_capacity(MAX_ENTRIES + 1)));
        }
        match &mut self.levels[level] {
            Pending::Children(children) => children.push(summary),
            Pending::Extents(_) => return Err(ContentError::InvalidRecord("rope builder role")),
        }
        Ok(())
    }
}

/// Builds the extent tree for `source`, emitting every finalized object in
/// child-before-parent order.
pub fn build_streaming<R: Read>(
    capacities: &ConstructionCapacities,
    source: R,
    consumer: &mut dyn FinalizedConsumer,
) -> ContentResult<MappingBuild> {
    build_streaming_with_predecessor(capacities, source, None, consumer)
}

/// Builds the extent tree for `source`, offering every chunk the stored payload
/// the base mapping holds at that chunk's own byte range.
///
/// The cursor is advanced by the builder's own logical position, which is the
/// chunk's start offset: the chunk at offset `n` of the result is offered the base
/// extent covering offset `n` of the base. A cursor that has run out of
/// correspondence offers nothing, and the construction is then byte for byte the
/// one without a base.
pub(crate) fn build_streaming_with_predecessor<R: Read>(
    capacities: &ConstructionCapacities,
    source: R,
    predecessor: Option<&mut PredecessorCursor<'_, '_, '_>>,
    consumer: &mut dyn FinalizedConsumer,
) -> ContentResult<MappingBuild> {
    let mut builder = ExtentBuilder::new(capacities);
    let mut predecessor = predecessor;
    if let Some(cursor) = predecessor.as_mut() {
        builder.set_page_hints(cursor.page_hints()?);
    }
    if predecessor.is_none() {
        const CHUNK_WAVE: usize = 64;
        let mut pending: Vec<Vec<u8>> = Vec::with_capacity(CHUNK_WAVE);
        let flush_wave = |pending: &mut Vec<Vec<u8>>,
                          builder: &mut ExtentBuilder,
                          consumer: &mut dyn FinalizedConsumer|
         -> ContentResult<()> {
            if pending.is_empty() {
                return Ok(());
            }
            let batch = std::mem::replace(pending, Vec::with_capacity(CHUNK_WAVE));
            for (object, len) in finalize_chunks_parallel(batch)? {
                let id = object.id();
                consumer.accept(object)?;
                builder.build.chunks = add(builder.build.chunks, 1)?;
                builder.push_extent(ExtentSlice::new(id, 0, len)?, consumer)?;
            }
            Ok(())
        };
        let scanned = FastCdc::new().scan(source, |chunk| {
            // Emit the first chunk at once so early-failure callers observe streamed output.
            if builder.logical_len() == 0 && pending.is_empty() {
                return builder.push_chunk(chunk, None, consumer).map(|_| ());
            }
            pending.push(chunk.to_vec());
            if pending.len() >= CHUNK_WAVE {
                flush_wave(&mut pending, &mut builder, consumer)?;
            }
            Ok(())
        })?;
        flush_wave(&mut pending, &mut builder, consumer)?;
        if scanned.bytes_scanned != builder.logical_len() {
            return Err(ContentError::InvalidRecord("chunk accounting"));
        }
        return builder.finish(consumer);
    }
    let scanned = FastCdc::new().scan(source, |chunk| {
        let start = builder.logical_len();
        let hint = match predecessor.as_mut() {
            Some(cursor) => cursor.hint(start, chunk.len() as u32)?,
            None => None,
        };
        builder.push_chunk(chunk, hint, consumer).map(|_| ())
    })?;
    if scanned.bytes_scanned != builder.logical_len() {
        return Err(ContentError::InvalidRecord("chunk accounting"));
    }
    builder.finish(consumer)
}

fn finalize_chunks_parallel(batch: Vec<Vec<u8>>) -> ContentResult<Vec<(FinalizedObject, u32)>> {
    let finalize = |raw: &[u8]| -> ContentResult<(FinalizedObject, u32)> {
        let len = u32::try_from(raw.len()).map_err(|_| ContentError::LengthOverflow)?;
        Ok((
            FinalizedObject::new(ObjectRole::Chunk, encode_chunk_object(raw)?)?,
            len,
        ))
    };
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, 6)
        .min(batch.len());
    if batch.len() < 8 || workers == 1 {
        return batch.iter().map(|c| finalize(c)).collect();
    }
    let stride = batch.len().div_ceil(workers);
    let mut parts: Vec<&[Vec<u8>]> = batch.chunks(stride).collect();
    let local = parts.pop().unwrap_or(&[]);
    let (remote, local_res) = std::thread::scope(|s| -> ContentResult<_> {
        let mut handles = Vec::with_capacity(parts.len());
        for (idx, slice) in parts.into_iter().enumerate() {
            match std::thread::Builder::new()
                .name(format!("layerfs-chunk-{idx}"))
                .spawn_scoped(s, move || {
                    slice
                        .iter()
                        .map(|c| finalize(c))
                        .collect::<ContentResult<Vec<_>>>()
                }) {
                Ok(h) => handles.push(h),
                Err(_) => {
                    for prev in handles {
                        let _ = prev.join();
                    }
                    return Err(ContentError::Io);
                }
            }
        }
        let local_res: ContentResult<Vec<_>> = local.iter().map(|c| finalize(c)).collect();
        let mut remote = Vec::with_capacity(handles.len());
        let mut join_err = false;
        for h in handles {
            match h.join() {
                Ok(res) => remote.push(res),
                Err(_) => join_err = true,
            }
        }
        if join_err {
            return Err(ContentError::Io);
        }
        Ok((remote, local_res))
    })?;
    let mut out = Vec::with_capacity(batch.len());
    for part in remote {
        out.extend(part?);
    }
    out.extend(local_res?);
    Ok(out)
}

/// Emits the defined empty mapping page and returns its summary.
pub fn emit_empty_leaf(
    consumer: &mut dyn FinalizedConsumer,
    build: &mut MappingBuild,
) -> ContentResult<NodeSummary> {
    emit_node(
        consumer,
        &ExtentNode::Leaf {
            subtree_logical_bytes: 0,
            extents: Vec::new(),
        },
        build,
        true,
        None,
    )
}

/// Emits the file-state root for an already-finished mapping.
pub fn emit_file_state(
    consumer: &mut dyn FinalizedConsumer,
    mapping_root: NodeSummary,
) -> ContentResult<ObjectId> {
    let state = FileState {
        logical_len: mapping_root.bytes,
        extent_count: mapping_root.extents,
        tree_level: mapping_root.level,
        profile_id: profile_id(),
        mapping_root: mapping_root.id,
    };
    let object = FinalizedObject::new(ObjectRole::FileState, encode_file_state(state)?)?
        .with_references(vec![mapping_root.id]);
    let id = object.id();
    consumer.accept(object)?;
    Ok(id)
}

/// Emits one mapping page; `hint` is the stored page offered as its advisory
/// delta base (#92), which never changes the page's identity.
pub(super) fn emit_node(
    consumer: &mut dyn FinalizedConsumer,
    node: &ExtentNode,
    build: &mut MappingBuild,
    root: bool,
    hint: Option<ObjectId>,
) -> ContentResult<NodeSummary> {
    if node.level() > MAX_LEVEL {
        return Err(ContentError::MappingDepthExceeded);
    }
    let role = match node {
        ExtentNode::Leaf { .. } => ObjectRole::ExtentLeaf,
        ExtentNode::Branch { .. } => ObjectRole::ExtentBranch,
    };
    let mut object =
        FinalizedObject::new(role, encode_node(node, root)?)?.with_references(node.references());
    if let Some(hint) = hint.filter(|hint| *hint != object.id()) {
        let mut predecessors = AdvisoryPredecessors::new();
        predecessors.push(hint, PredecessorProvenance::OriginalBase)?;
        object = object.with_predecessors(predecessors);
    }
    let summary = NodeSummary {
        id: object.id(),
        bytes: node.logical_len(),
        extents: node.extent_count(),
        level: node.level(),
    };
    consumer.accept(object)?;
    build.nodes = add(build.nodes, 1)?;
    Ok(summary)
}

pub(super) fn add(left: u64, right: u64) -> ContentResult<u64> {
    left.checked_add(right).ok_or(ContentError::LengthOverflow)
}
