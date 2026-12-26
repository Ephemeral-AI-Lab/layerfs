//! Atomic file changes: one private Workspace per call, changed, committed
//! once and closed.
pub mod ahead;
mod closest;
pub mod copy_at;
pub mod edit;
pub mod guard;
pub mod mutation;
pub mod patch;
pub mod plan;
mod preview;
pub mod recursive;
pub mod run;
