//! Three-way merge of immutable roots, conflict markers and `.lww` rules.
//!
//! Entry module: declarations and re-exports only.

mod branch_time;
pub mod decide;
pub(crate) mod outcome;
mod pages;
pub(crate) mod plan;
pub(crate) mod roots;
pub mod rule;
pub(crate) mod serial;
mod workspace_time;

pub use branch_time::{
    stamp_branch_merge, stamp_publication, verify_publication_times, BranchMergeTime,
    MergeTimeContext,
};
pub use decide::markers::{paths_with_markers, text_has_markers};
pub use decide::text::{has_markers, merge3, Hunk, TextMerge};
pub use outcome::{
    Conflict, ConflictKind, LoadedRules, LwwDecision, MergeInput, MergeOutcome, RuleFile,
    RulesFrom, Side, WalkSide,
};
pub use roots::merge_roots;
pub use rule::choices::UnitChecks;
pub use rule::lww::{Rule, Rules};
pub use rule::revert::{revert_units, revert_units_with_peer, RevertInput, RevertPeer, Reverted};
pub use rule::units::{
    classify_units, decide_units, unit_changes, DirectoryChanges, MergeUnit, UnitChange,
    UnitReport, Units,
};
pub use workspace_time::{stamp_workspace_merge, WorkspaceMergeTime};
