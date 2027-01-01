//! Timing scopes and completed reports.
//!
//! This entry module declares the timer modules and re-exports their public
//! surface. Types, state, bounds and control flow live in the
//! dedicated sibling modules.
//!
//! [`Timing`](crate::timer::Timing) starts or disables a recording and hands out
//! a [`TimingScope`](crate::timer::TimingScope) to the operation. A pending scope
//! is single-use: calling
//! [`run`](crate::timer::TimingScope::run) starts its timer, runs the operation
//! and returns the unchanged `Result`. Child scopes are created from the handle
//! that `run` passes to the operation, so a child can never outlive its parent's
//! measured region.

mod limits;
mod recording;
mod report;
mod scope;
pub mod waits;

pub use recording::{MAX_DEPTH, MAX_LABEL_BYTES, MAX_NODES};
pub use report::{Completeness, NodeOutcome, TimingNode, TimingReport};
pub use scope::{Active, Pending, Timing, TimingScope};

pub use limits::{RecordingLimits, MAX_RECORDING_BYTES, NODE_CHARGE};
