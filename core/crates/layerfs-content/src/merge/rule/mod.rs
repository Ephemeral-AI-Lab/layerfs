//! Merge rules: last-writer-wins from `/.lww`, merge units and final tree selection.
//!
//! Entry module: declarations only.

pub(crate) mod inputs;
pub mod lww;
pub(crate) mod placement;
pub(crate) mod selection;
pub(crate) mod units;
