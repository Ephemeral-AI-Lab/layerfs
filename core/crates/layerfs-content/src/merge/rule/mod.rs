//! Merge rules: last-writer-wins from `/.lww`, merge units and unit reverts.
//!
//! Entry module: declarations only.

pub(crate) mod choices;
pub mod lww;
pub(crate) mod revert;
pub(crate) mod units;
