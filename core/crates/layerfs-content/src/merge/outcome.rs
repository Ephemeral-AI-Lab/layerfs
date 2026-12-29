//! Merge requests, outcomes and conflict records.

use crate::compare::{BindingHints, DifferenceWork};
use crate::filesystem::FilesystemRootId;
use crate::object::inode_leaf::InodeKind;
use crate::object::ObjectId;
use crate::policy::{ConstructionCapacities, ConstructionPolicy};

use super::decide::text::Hunk;
use super::rule::lww::Rules;

/// Kind of one conflicting path, ordered as declared.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ConflictKind {
    /// Both sides changed a file's lines differently.
    Content,
    /// Both sides added different files at one path.
    AddAdd,
    /// Ours changed a file theirs deleted.
    ModifyDelete,
    /// Ours deleted a file theirs changed.
    DeleteModify,
    /// The sides disagree on the entry's kind.
    Type,
    /// Both changed a file that is not text (not UTF-8, or it holds a NUL
    /// byte; a version too large to merge is judged by its first 8,000
    /// bytes); ours is kept unmarked.
    Binary,
    /// A file still holds an unresolved marker block.
    Markers,
    /// Both changed a file's mode, to different modes; the decided entry's
    /// mode is kept (#352 F-052).
    Mode,
    /// Both changed a file one of whose versions is larger than a merge
    /// compares line by line, and whose first 8,000 bytes are text; ours
    /// is kept unmarked (#1265).
    TooLarge,
    /// Both changed one attribute key of a file other than its mode and
    /// mtime, to different values; the decided entry's value is kept
    /// (#1395).
    Attribute,
}

impl ConflictKind {
    /// The SDK's name for the kind.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Content => "content",
            Self::AddAdd => "add/add",
            Self::ModifyDelete => "modify/delete",
            Self::DeleteModify => "delete/modify",
            Self::Type => "type",
            Self::Binary => "binary",
            Self::Markers => "markers",
            Self::Mode => "mode",
            Self::TooLarge => "too_large",
            Self::Attribute => "attribute",
        }
    }
}

/// One conflicting path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Conflict {
    /// Absolute path.
    pub path: String,
    /// Kind.
    pub kind: ConflictKind,
    /// Marker blocks written into the file, in order.
    pub hunks: Vec<Hunk>,
}

/// One path a `.lww` rule decided.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LwwDecision {
    /// Absolute path.
    pub path: String,
    /// True when ours was newer or as new.
    pub kept_ours: bool,
    /// True when the kept side had deleted the path.
    pub deleted: bool,
    /// The deciding rule as written.
    pub rule: String,
}

/// One path a `/.lww` load resolved, with the entry's identity. The load
/// reads a path's text only through its kind and content root, so two
/// entries with the same identity read the same text.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuleFile {
    /// Absolute path read.
    pub path: String,
    /// Kind and content root of the entry; `None` when the path was absent.
    pub entry: Option<(InodeKind, ObjectId)>,
}

/// The rules one merge's `/.lww` load produced and every path the load
/// resolved, in read order, `/.lww` first. A later merge may reuse the
/// rules when every recorded path resolves to the same identity on its
/// rules side: the identity fixes the bytes, so its load would read the
/// same files, includes and absence included.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoadedRules {
    pub(crate) rules: Rules,
    pub(crate) files: Vec<RuleFile>,
}

impl LoadedRules {
    /// The parsed /.lww rules loaded from the merge side.
    pub fn rules(&self) -> &Rules {
        &self.rules
    }
}

/// Which side's `/.lww` decides.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RulesFrom {
    /// Ours (a Branch merge reads the left Branch).
    Ours,
    /// Theirs (a Workspace Commit reads the Branch head).
    Theirs,
}

/// One side of a merge.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Side {
    /// Ours.
    Ours,
    /// Theirs.
    Theirs,
}

/// The side a merge walks: its changes from the base name the serials to
/// decide, and the result is built on the other side's tree. The result is
/// the same either way, but for serial numbers and root ids.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WalkSide {
    /// Ours.
    Ours,
    /// Theirs.
    Theirs,
    /// The side whose inode table differs less from the base's, ours on a
    /// tie: a probe of both tables' branch pages chooses before the walk.
    Smaller,
}

/// One merge request.
pub struct MergeInput<'a> {
    /// Common ancestor root.
    pub base: FilesystemRootId,
    /// Our root.
    pub ours: FilesystemRootId,
    /// Their root.
    pub theirs: FilesystemRootId,
    /// Marker labels of ours and theirs.
    pub labels: [&'a str; 2],
    /// Side whose `/.lww` applies.
    pub rules_from: RulesFrom,
    /// A previous merge's loaded rules, reused when every path its load
    /// resolved carries the same identity on `rules_from`'s side. The check
    /// re-resolves those paths here; one mismatch loads again.
    pub reuse_rules: Option<&'a LoadedRules>,
    /// Construction policy of merged files.
    pub policy: ConstructionPolicy,
    /// Construction capacities of merged files.
    pub capacities: &'a ConstructionCapacities,
    /// Recorded name bindings that name the changed inodes top down; without
    /// them, or when they cannot name every one, a breadth-first walk does.
    pub hints: Option<&'a dyn BindingHints>,
    /// The side whose changes from the base the merge walks; every other
    /// serial keeps the opposite side's value, on which the result is built.
    /// A decision is named on ours' tree where ours holds the serial, else on
    /// theirs', so paths, `.lww` matches and conflicts do not depend on the
    /// side walked; a bounded merge (the lane) names on the side it walks.
    /// A walk of theirs that meets a case only a walk of ours decides as
    /// today walks ours instead ([`MergeOutcome::walked`]). With
    /// [`WalkSide::Smaller`], refused with a `bound`, a probe chooses.
    pub decide_from: WalkSide,
    /// When set, a merge with more paths to decide is refused
    /// `BoundedCapacityExceeded { what: "merge.bound" }` before any decision;
    /// files whose inline mode or time alone the walked side changed are held
    /// to eight times the bound instead. When set, the merge runs in the
    /// publication lane and merges text line by line only within
    /// `MAXIMUM_TEXT_BYTES` (#1265).
    pub bound: Option<usize>,
}

/// One completed merge.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MergeOutcome {
    /// The merged root, with marker files where conflicts are.
    pub root: FilesystemRootId,
    /// Conflicting paths, in path order; at one path by kind with the
    /// metadata conflicts (`mode`, then `attribute`) last, then hunks.
    pub conflicts: Vec<Conflict>,
    /// `.lww` decisions, in path order; at one path by rule.
    pub lww: Vec<LwwDecision>,
    /// The rules the merge loaded and the paths the load resolved;
    /// `None` when it loaded none: its roots were equal, or it verified a
    /// caller's rules (which the caller still holds) for this result.
    pub rules: Option<LoadedRules>,
    /// Each conflicted file the merge wrote, by content root (sorted), and
    /// whether its bytes hold a complete marker block (#272): a retry
    /// decides an untouched one without reading it.
    pub verdicts: Vec<(ObjectId, bool)>,
    /// Changed serials decided, a walk of theirs that stopped for a walk of
    /// ours included.
    pub decided: usize,
    /// Sorted-tree work: the side probe's, a stopped walk's and the walk's.
    pub work: DifferenceWork,
    /// True when recorded bindings named the changed inodes.
    pub hinted: bool,
    /// What naming from recorded bindings did, on both sides, a stopped
    /// walk's included.
    pub naming: crate::compare::NamingWork,
    /// The side the merge walked: the one chosen, or ours when a walk of
    /// theirs walked ours instead; ours when nothing was walked.
    pub walked: Side,
}

impl MergeOutcome {
    /// True when no path conflicted.
    pub fn clean(&self) -> bool {
        self.conflicts.is_empty()
    }
}
