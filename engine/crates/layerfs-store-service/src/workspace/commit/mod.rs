//! A Workspace's Commit: capture, construction, merge, publication and
//! settlement.
pub(crate) mod announced;
pub mod captured;
pub mod digests;
mod finish;
pub(crate) mod fused;
pub mod hints;
pub(crate) mod live;
pub mod merge;
pub mod outcome;
pub(crate) mod pipeline;
pub mod producer;
pub mod run;
pub mod settle;
mod validate;
