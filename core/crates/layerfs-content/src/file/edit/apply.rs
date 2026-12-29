//! Known-edit construction: one dispatch on the declared final length.
//!
//! The base is opened once, the edit stream is validated once and the
//! representation of the *result* decides the route, never the route deciding the
//! result: below the cutoff the final whole object is assembled into one
//! allocation, at or above it the retained bytes and the replacements run through
//! the same canonical builder complete-file construction uses. A stream whose
//! replacements are all byte-identical to their base ranges returns the base root
//! itself.

use std::cell::RefCell;

use layerfs_telemetry::timer::{Active, TimingScope};

use super::ahead::LeavesAhead;
use super::pages::{Pages, Tree};
use super::replacement::Replacement;
use super::runs::{PlanRuns, ReplacementRuns};
use super::source::Source;
use super::tree::{concat_optional, leaf, split};
use crate::error::{ContentError, ContentResult};
use crate::file::content::{begin_whole_file_object, ConstructedFile, WHOLE_VALUE_HEADER};
use crate::file::edit::finish::{emit_empty_representation, emit_file_state};
use crate::file::edit::input::{EditSequence, EditSource, IndexedEditSource, Plan, Segment};
use crate::file::edit::noop::{compare_source, NoOpVerdict};
use crate::file::mapping::{Aligner, FileState, NodeSummary, PageCache};
use crate::file::view::FileView;
use crate::file::{FileRun, FileRuns};
use crate::object::{
    AdvisoryPredecessors, AuthenticatedObjects, FinalizedConsumer, FinalizedObject, ObjectId,
    ObjectRole,
};
use crate::policy::{ConstructionCapacities, ConstructionPolicy};

/// One known edit: the immutable base, the declared stream and its bytes.
pub struct EditRequest<'a> {
    /// Root of the immutable base.
    pub root: ObjectId,
    /// Validated ordered edits in current-result coordinates.
    pub edits: &'a dyn EditSequence,
    /// Bounded replacement byte source.
    pub source: &'a dyn EditSource,
}

/// One indexed edit over an already-authenticated, retained base classification.
///
/// The caller keeps the view and demand provider in the same authorized operation
/// context. Construction borrows the view; it never reopens or reclassifies its
/// root. Source and edit records remain stable across the planned passes.
pub struct IndexedEditRequest<'a> {
    /// Retained authenticated base, including its original root bytes.
    pub view: &'a FileView,
    /// Ordered final edits in current-result coordinates.
    pub edits: &'a dyn EditSequence,
    /// Fallible indexed metadata and replacement runs.
    pub source: &'a dyn IndexedEditSource,
}

struct Input<'a> {
    edits: &'a dyn EditSequence,
    source: Source<'a>,
}

/// Applies one known edit and emits the finalized result to `consumer`.
pub fn apply_edits(
    policy: ConstructionPolicy,
    capacities: &ConstructionCapacities,
    reader: &dyn AuthenticatedObjects,
    request: EditRequest<'_>,
    consumer: &mut dyn FinalizedConsumer,
    scope: TimingScope<'_>,
) -> ContentResult<ConstructedFile> {
    policy.validated()?;
    scope.run(|edit| {
        let view = FileView::open(reader, request.root, edit.child("edit.base"))?;
        apply_view(
            policy,
            capacities,
            reader,
            &view,
            Input {
                edits: request.edits,
                source: Source::Legacy(request.source),
            },
            consumer,
            edit,
        )
    })
}

/// Applies the same canonical driver to a retained view and fallible indexed
/// source. Policy-derived capacities and declared base length are checked before
/// source demands or consumer acceptance. The caller retains all providers and
/// original failed/accepted-operation custody and fences them.
pub fn apply_indexed_edits_view(
    policy: ConstructionPolicy,
    capacities: &ConstructionCapacities,
    reader: &dyn AuthenticatedObjects,
    request: IndexedEditRequest<'_>,
    consumer: &mut dyn FinalizedConsumer,
    scope: TimingScope<'_>,
) -> ContentResult<ConstructedFile> {
    let policy = policy.validated()?;
    if *capacities != policy.capacities() {
        return Err(ContentError::InvalidRecord("edit policy capacities"));
    }
    scope.run(|edit| {
        apply_view(
            policy,
            capacities,
            reader,
            request.view,
            Input {
                edits: request.edits,
                source: Source::Indexed(request.source),
            },
            consumer,
            edit,
        )
    })
}

fn apply_view(
    policy: ConstructionPolicy,
    capacities: &ConstructionCapacities,
    reader: &dyn AuthenticatedObjects,
    view: &FileView,
    request: Input<'_>,
    consumer: &mut dyn FinalizedConsumer,
    edit: &TimingScope<'_, Active>,
) -> ContentResult<ConstructedFile> {
    if view.logical_len() != request.edits.base_len() {
        return Err(ContentError::InvalidEdit {
            what: "declared base length",
        });
    }
    if request.edits.is_empty() {
        // Nothing was declared: the base root is the exact result.
        return Ok(ConstructedFile {
            root: view.root(),
            logical_len: view.logical_len(),
            counters: crate::file::edit::EditCounters::default(),
        });
    }
    let final_len = request.edits.final_len();
    let representation = policy.representation(final_len);
    // One mapping-page memo for the whole operation. The comparison pass fills
    // it as it navigates, and the construction pass reads the pages it names
    // from it instead of demanding them a second time.
    let mut pages = PageCache::new();
    if let NoOpVerdict::Equal = compare_source(
        view,
        reader,
        request.edits,
        request.source,
        &mut pages,
        edit.child("edit.compare"),
    )? {
        // Every replacement was byte-identical, so the result is the base.
        return Ok(ConstructedFile {
            root: view.root(),
            logical_len: view.logical_len(),
            counters: crate::file::edit::EditCounters::default(),
        });
    }
    match representation {
        crate::policy::Representation::Empty => {
            let emitted = emit_empty_representation(consumer)?;
            Ok(ConstructedFile {
                root: emitted.root,
                logical_len: 0,
                counters: crate::file::edit::EditCounters::default(),
            })
        }
        crate::policy::Representation::WholeFile => {
            // The canonical object is the sink: its envelope and value header
            // are written first and its payload area is reserved exactly, so
            // the assembly appends into the object that is emitted instead of
            // building a payload, a value and a canonical copy of it.
            let mut canonical = begin_whole_file_object(capacities, final_len)?;
            let logical_len = assemble_into(
                view,
                reader,
                request.edits,
                request.source,
                &mut pages,
                &mut canonical,
                edit.child("edit.assemble"),
            )?;
            let payload = crate::object::HEADER_LEN
                + crate::object::VALUE_LEN_BYTES
                + WHOLE_VALUE_HEADER
                + logical_len as usize;
            if final_len != logical_len || canonical.len() != payload {
                return Err(ContentError::LengthMismatch {
                    expected: final_len,
                    actual: logical_len,
                });
            }
            let mut object = edit
                .child("content.identify")
                .run(|_| FinalizedObject::new(ObjectRole::WholeFile, canonical))?;
            if view.root() != object.id() {
                object = object.with_predecessors(AdvisoryPredecessors::explicit(view.root())?);
            }
            let root = object.id();
            edit.child("content.emit")
                .run(|_| consumer.accept(object))?;
            Ok(ConstructedFile {
                root,
                logical_len,
                counters: crate::file::edit::EditCounters::default(),
            })
        }
        crate::policy::Representation::Chunked => match view.file_state()? {
            // The view already acquired and decoded the base root, so the
            // chunked route is handed that decoded state instead of reading
            // and decoding the same object a second time.
            Some(state) => replace_chunked(
                capacities, state, reader, &request, consumer, &mut pages, edit,
            ),
            None => stream_combined(capacities, view, &request, consumer, edit),
        },
    }
}

/// Assembles the whole result into `out`, from retained ranges and replacements,
/// without reading any discarded range.
///
/// `out` is the caller's buffer: on the whole-file route it is the canonical
/// object's own pre-sized allocation, and its current length is where the payload
/// begins. The returned value is the payload length this assembly emitted, which
/// the caller checks against the declared final length.
#[allow(clippy::too_many_arguments)]
fn assemble_into(
    view: &FileView,
    reader: &dyn AuthenticatedObjects,
    stream: &dyn EditSequence,
    source: Source<'_>,
    pages: &mut PageCache,
    out: &mut Vec<u8>,
    scope: TimingScope<'_, layerfs_telemetry::timer::Pending>,
) -> ContentResult<u64> {
    scope.run(|assemble| assemble_inner(view, reader, stream, source, pages, out, assemble))
}

#[allow(clippy::too_many_arguments)]
fn assemble_inner(
    view: &FileView,
    reader: &dyn AuthenticatedObjects,
    stream: &dyn EditSequence,
    source: Source<'_>,
    pages: &mut PageCache,
    out: &mut Vec<u8>,
    scope: &TimingScope<'_, layerfs_telemetry::timer::Active>,
) -> ContentResult<u64> {
    let payload_start = out.len();
    // One plan yields each segment only when assembly reaches it. A chunked
    // base keeps one cursor for all retained runs, so shared pages retain the
    // same memo without holding an operation-sized segment list.
    let mut plan = Plan::new(stream);
    let mut cursor = match view.file_state()? {
        Some(state) => Some(crate::file::mapping::RangeCursor::new(
            reader, state, pages, scope,
        )?),
        None => None,
    };
    while let Some(segment) = plan.advance()? {
        match segment {
            Segment::Retain { base } => {
                if base.1 > base.0 {
                    match &mut cursor {
                        Some(cursor) => {
                            cursor.read_segment(base.0..base.1, out, pages)?;
                        }
                        None => {
                            view.read_range(reader, base.0..base.1, out, scope)?;
                        }
                    }
                }
            }
            Segment::Replace { index, len, .. } => {
                // The replaced base range is deliberately not read: only the
                // replacement bytes enter the assembled result.
                append_replacement(source, index, len, out)?;
            }
        }
    }
    Ok(out.len() as u64 - payload_start as u64)
}

fn append_replacement(
    source: Source<'_>,
    index: usize,
    length: u64,
    sink: &mut Vec<u8>,
) -> ContentResult<()> {
    source.check_legacy_length(index, length)?;
    let mut source = ReplacementRuns::new(source, index, length)?;
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        match source.read_run(&mut buffer)? {
            FileRun::Data(count) => sink.extend_from_slice(&buffer[..count]),
            FileRun::Zero(length) => {
                let count = usize::try_from(length).map_err(|_| ContentError::LengthOverflow)?;
                let end = sink
                    .len()
                    .checked_add(count)
                    .ok_or(ContentError::LengthOverflow)?;
                sink.resize(end, 0);
            }
            FileRun::End => break,
        }
    }
    Ok(())
}

/// Applies one ordered edit stream to a chunked base with stored-node splits.
///
/// Each edit is four operations over subtrees: split the running mapping at the
/// replacement start, split the remainder at the end of the deleted range, scan the
/// replacement into its own subtree, and join the three parts. A subtree the edit
/// does not touch keeps its stored identity and is never read again, and only the
/// pages the final mapping reaches are published.
fn replace_chunked(
    capacities: &ConstructionCapacities,
    state: FileState,
    reader: &dyn AuthenticatedObjects,
    request: &Input<'_>,
    consumer: &mut dyn FinalizedConsumer,
    memo: &mut PageCache,
    edit: &TimingScope<'_, Active>,
) -> ContentResult<ConstructedFile> {
    // One read of the base root per edit, not two: the state the view decoded is
    // the state this route starts from, and the summary is derived from it.
    let mut mapping = Tree::Stored(NodeSummary {
        id: state.mapping_root,
        bytes: state.logical_len,
        extents: state.extent_count,
        level: state.tree_level,
    });
    let mut pages = Pages::new(reader, consumer, memo, state);
    let mut aligner = Aligner::new(state);
    let mut ahead = LeavesAhead::new(state);
    // Result position minus base position after the edits applied so far.
    let mut shift = 0_i128;
    // The order every split and join relies on: an edit starts at or after the
    // end of the result of the edit before it (edits are in current-result
    // coordinates). `Plan` checks the same rule; this loop, which reads the
    // stream itself, must not trust a sequence it did not check.
    let mut result_end = 0_u64;
    for index in 0..request.edits.len() {
        let declared = request.edits.edit_at(index)?;
        let start = declared.start();
        let replacement_len = declared.replacement_len();
        if start < result_end || declared.end() < start {
            return Err(ContentError::InvalidEdit {
                what: "coordinate before current result",
            });
        }
        let base_start = u64::try_from(i128::from(start) - shift).unwrap_or(0);
        // Resolve fallible metadata before boundary work or base demands: an
        // original metadata refusal must stop the edit before any page is read
        // (the read-ahead opens pages of the base), split or output.
        request
            .source
            .check_indexed_length(index, replacement_len)?;
        ahead.reach(index, request.edits, &mut pages)?;
        let mut source = ReplacementRuns::from_length(request.source, index, replacement_len);
        let (left, tail) = edit
            .child("edit.split")
            .run(|_| split(&mut pages, mapping, start, true))?;
        // The replaced range is not part of the result: what the split built
        // for it is freed here and never encoded.
        let (_, right) = edit.child("edit.split").run(|_| match tail {
            Some(tail) => split(&mut pages, tail, declared.removed_len(), true),
            None if declared.removed_len() == 0 => Ok((None, None)),
            None => Err(ContentError::InvalidRange {
                start: declared.removed_len(),
                end: declared.removed_len(),
                length: 0,
            }),
        })?;
        // Keep the legacy source's original check and failure ordering. The
        // indexed source already resolved its fallible metadata before splits.
        request.source.check_legacy_length(index, replacement_len)?;
        let middle = if replacement_len == 0 {
            None
        } else {
            // The replacement is scanned into its own subtree through the same
            // canonical builder complete construction uses. Each new payload is
            // offered the base payload its byte range corresponds to (#352 F-005);
            // the hint is physical only, and a pure deletion never pays for it.
            aligner.anchor(start, base_start, replacement_len, &mut pages)?;
            edit.child("content.chunk").run(|_| {
                let pages = RefCell::new(&mut pages);
                let mut sink = Replacement::new(&pages, start);
                let mut hint = |offset: u64, len: u64, id: ObjectId| {
                    let at = start.saturating_add(offset);
                    aligner.offer(at, len, id, &mut **pages.borrow_mut())
                };
                let build =
                    crate::file::chunk_runs::build(capacities, &mut source, &mut hint, &mut sink)?;
                build.root.map(|root| sink.into_tree(root)).transpose()
            })?
        };
        shift = shift + i128::from(replacement_len) - i128::from(declared.removed_len());
        result_end = start.saturating_add(replacement_len);
        let prefix = concat_optional(&mut pages, left, middle)?;
        mapping = match concat_optional(&mut pages, prefix, right)? {
            Some(mapping) => mapping,
            None => leaf(&mut pages, Vec::new())?,
        };
        // The next edit starts after this replacement.
        pages.seal(&mut mapping, start.saturating_add(replacement_len))?;
    }
    let logical_len = mapping.bytes();
    if logical_len != request.edits.final_len() {
        return Err(ContentError::LengthMismatch {
            expected: request.edits.final_len(),
            actual: logical_len,
        });
    }
    // The held pages the final mapping reaches are published children first, then
    // the file state that opens it. Nothing the edit discarded is emitted.
    let root = edit.child("edit.finish").run(|_| pages.finish(&mapping))?;
    Ok(ConstructedFile {
        root,
        logical_len,
        counters: pages.counters,
    })
}

/// Streams a whole-file base and its replacements through the complete builder.
fn stream_combined(
    capacities: &ConstructionCapacities,
    view: &FileView,
    request: &Input<'_>,
    consumer: &mut dyn FinalizedConsumer,
    edit: &TimingScope<'_, Active>,
) -> ContentResult<ConstructedFile> {
    let mut source = PlanRuns::new(view, request.edits, request.source)?;
    let build = edit.child("content.chunk").run(|_| {
        crate::file::chunk_runs::build(
            capacities,
            &mut source,
            &mut crate::file::chunk_runs::no_hint,
            consumer,
        )
    })?;
    if build.logical_len != request.edits.final_len() {
        return Err(ContentError::LengthMismatch {
            expected: request.edits.final_len(),
            actual: build.logical_len,
        });
    }
    let emitted = edit
        .child("edit.finish")
        .run(|_| emit_file_state(consumer, build))?;
    Ok(ConstructedFile {
        root: emitted.root,
        logical_len: emitted.logical_len,
        counters: crate::file::edit::EditCounters::default(),
    })
}
