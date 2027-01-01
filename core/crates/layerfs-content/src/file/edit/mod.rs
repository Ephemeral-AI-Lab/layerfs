//! Known-edit construction: checked input, bounded held pages and final emission.
//!
//! Entry module: declarations and re-exports only.

mod ahead;
mod apply;
pub(crate) mod coalesce;
mod finish;
mod input;
pub(crate) mod noop;
mod pages;
mod replacement;
mod runs;
mod tree;
mod zero;

pub use ahead::EDITS_AHEAD;
pub use apply::{apply_indexed_edits_view, IndexedEditRequest};
pub use coalesce::coalesce_adjacent;
pub use finish::{emit_empty_representation, EmittedRoot};
pub use input::{Edit, EditSequence, IndexedEditSource};
pub use input::{Plan, Segment};
pub use noop::{NoOpVerdict, COMPARE_WINDOW_BYTES};
pub use pages::EditCounters;
