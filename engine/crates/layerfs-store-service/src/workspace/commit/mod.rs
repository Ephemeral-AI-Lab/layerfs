//! A Workspace's Commit: capture, construction, merge, publication and
//! settlement.
pub mod captured;
pub mod digests;
pub(crate) mod fused;
pub mod hints;
pub(crate) mod live;
pub mod merge;
pub mod outcome;
pub(crate) mod pipeline;
pub mod producer;
pub mod resolve;
pub mod run;
pub mod settle;

pub use live::{content_differs, fence_judged, Fenced};
