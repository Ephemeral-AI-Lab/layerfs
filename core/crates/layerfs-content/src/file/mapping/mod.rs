//! Extent-tree mapping: typed fields, canonical codec, streaming build and read.
//!
//! Entry module: declarations and re-exports only.

mod align;
mod build;
mod codec;
mod extents;
mod hints;
pub(crate) mod node;
mod predecessor;
mod read;
mod repeated;
mod walk;

pub(crate) use align::Aligner;
pub(crate) use build::build_streaming_with_predecessor;
pub use build::{build_streaming, emit_empty_leaf, emit_file_state, ExtentBuilder, MappingBuild};
pub use codec::{
    begin_chunk_object, chunk_canonical_len, chunk_id, decode_chunk_payload, decode_file_state,
    decode_node, decode_node_with_context, encode_chunk_object, encode_file_state, encode_node,
    profile_id, ChunkIdentity, CHUNK_MAGIC, FILE_STATE_CANONICAL_BYTES,
};
pub use extents::{Extent, ExtentCursor};
pub use hints::{page_at, PageHints, PAGE_HINT_BRANCH_READS};
pub use node::{
    ChildDescriptor, ExtentNode, ExtentSlice, FileState, NodeSummary, MAX_ENTRIES, MAX_LEVEL,
    MAX_NODE_OBJECT_BYTES, MIN_ENTRIES,
};
pub use predecessor::PredecessorBase;
pub(crate) use predecessor::PredecessorCursor;
pub(crate) use read::read_shared_range;
pub use read::{
    read_range, read_range_within, PageCache, RangeCursor, ReadCounters, ReadStream,
    READ_NAVIGATION_CACHE_PAGES, READ_NAVIGATION_WAVE, READ_WAVE_BYTES, READ_WAVE_OBJECTS,
};
pub(crate) use walk::{MappingWalk, PageSource, SinglePage};
