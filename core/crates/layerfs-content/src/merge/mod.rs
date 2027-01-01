//! Three-way merge of immutable roots, conflict markers and `.lww` rules.
//!
//! Entry module: declarations and re-exports only.

mod branch_time;
pub mod decide;
pub(crate) mod outcome;
mod pages;
pub(crate) mod plan;
mod replaced;
pub(crate) mod roots;
pub mod rule;
pub(crate) mod serial;
mod workspace_time;

pub use branch_time::{
    stamp_branch_merge, stamp_publication, verify_publication_times, BranchMergeTime,
    MergeTimeContext,
};
pub use decide::marked::{MarkedFiles, MarkerCheck};
pub use decide::markers::{paths_with_markers, text_has_markers};
pub use decide::text::{has_markers, merge3, Hunk, TextMerge};
pub use outcome::{
    Conflict, ConflictKind, LoadedRules, LwwDecision, MergeInput, MergeOutcome, RuleFile,
    RulesFrom, Side, WalkSide,
};
pub use roots::{merge_roots, merge_roots_with_destination};
pub use rule::lww::{Rule, Rules};
pub use rule::revert::{revert_units, RevertInput, Reverted};
pub use rule::units::{decide_units, unit_changes, MergeUnit, UnitChange, UnitReport, Units};
pub use workspace_time::{stamp_workspace_merge, WorkspaceMergeTime};
