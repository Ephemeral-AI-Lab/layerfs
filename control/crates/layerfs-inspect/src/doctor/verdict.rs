//! One verdict per node (layerfs-project#227 §2.2, §3.2): a probe returns
//! a [`Verdict`]; nothing writes into a shared collector. A node with
//! children carries a [`Rollup`]: the worst status in its subtree, itself
//! included, with counts per status.
use super::remedy::Remedy;
use crate::node::kind::Id;
use layerfs_protocol::sdk::SdkValue;

/// A node's status: the existing severities plus `not_checked` (D12).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Status {
    /// Reached and usable.
    Ok,
    /// A normal state worth saying; blocks nothing.
    Notice,
    /// Usable, and something is wrong.
    Warning,
    /// Not usable until fixed.
    Error,
    /// Not probed (blocked, or tried with no verdict).
    NotChecked,
}

impl Status {
    /// Every status, the worst first: the order a rollup is chosen by and
    /// `--fail-on` compares with (`not_checked` ranks above `notice` and
    /// below `warning`).
    pub const WORST_FIRST: [Status; 5] = [
        Status::Error,
        Status::Warning,
        Status::NotChecked,
        Status::Notice,
        Status::Ok,
    ];

    /// Its place counted from the best (`ok` is 0).
    pub fn rank(self) -> usize {
        let at = Self::WORST_FIRST.iter().position(|s| *s == self);
        Self::WORST_FIRST.len() - 1 - at.unwrap_or(0)
    }

    /// The worse of two statuses.
    pub fn worse(self, other: Status) -> Status {
        if self.rank() >= other.rank() {
            self
        } else {
            other
        }
    }

    /// Its word: `ok`, `notice`, `warning`, `error`, `not_checked`.
    pub fn word(self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Notice => "notice",
            Status::Warning => "warning",
            Status::Error => "error",
            Status::NotChecked => "not_checked",
        }
    }

    /// The status whose word is `word`.
    pub fn named(word: &str) -> Option<Status> {
        Self::WORST_FIRST.into_iter().find(|s| s.word() == word)
    }

    /// Whether a node of this status blocks the nodes that depend on it
    /// (§1.2): `error` and `not_checked` do; `warning` and `notice` do not.
    pub fn blocks(self) -> bool {
        matches!(self, Status::Error | Status::NotChecked)
    }
}

/// Why a node that was tried, or would have been, has no verdict and no
/// `blocked_by`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    /// Its budget or the worker request's deadline ran out.
    Timeout,
    /// An operation holds it, or admission refused the read.
    Busy,
    /// The probe's or the worker's reply did not arrive or could not be read.
    Lost,
    /// A bounded read stopped before the end (mount holders past 64 rows).
    Incomplete,
    /// Ctrl-C or an SDK abort ended the walk first.
    Cancelled,
}

impl Reason {
    /// Every reason, in the order of §3.2.
    pub const ALL: [Reason; 5] = [
        Reason::Timeout,
        Reason::Busy,
        Reason::Lost,
        Reason::Incomplete,
        Reason::Cancelled,
    ];

    /// Its word.
    pub fn word(self) -> &'static str {
        match self {
            Reason::Timeout => "timeout",
            Reason::Busy => "busy",
            Reason::Lost => "lost",
            Reason::Incomplete => "incomplete",
            Reason::Cancelled => "cancelled",
        }
    }
}

/// The dependency that kept a node from being probed:
/// `blocked_by: { <kind>: <name>, status }`.
#[derive(Clone, Debug, PartialEq)]
pub struct Blocked {
    /// The dependency.
    pub by: Id,
    /// Its status (`error` or `not_checked`).
    pub status: Status,
}

impl Blocked {
    /// `{ <kind>: <name>, status }`.
    pub fn to_sdk(&self) -> SdkValue {
        SdkValue::Map(vec![
            self.by.key(),
            ("status".to_owned(), SdkValue::text(self.status.word())),
        ])
    }
}

/// One node's verdict. An `ok` verdict has no check, message, evidence or
/// fix. A finding (`notice`, `warning`, `error`) names its `check` (a code
/// of `probe::CHECKS`), a one-line `message` and its `evidence`; an `error`
/// or `warning` carries a proven `remedy` or a `no_fix_reason` (D6). A
/// `not_checked` verdict has `blocked_by` or `reason`, never both.
#[derive(Clone, Debug, PartialEq)]
pub struct Verdict {
    /// Its status.
    pub status: Status,
    /// The check code, for every status but `ok` (optional on a
    /// `not_checked` that names no single check).
    pub check: Option<&'static str>,
    /// One line, for every status but `ok`.
    pub message: Option<String>,
    /// The values the verdict rests on: names, state words, numbers; never
    /// a secret or a URL with a password. `Null` when `ok`.
    pub evidence: SdkValue,
    /// The proven remedy, when one is.
    pub remedy: Option<Remedy>,
    /// Why there is none, on an `error` or `warning` with no remedy.
    pub no_fix_reason: Option<String>,
    /// The dependency that blocked it.
    pub blocked_by: Option<Blocked>,
    /// Why it has no verdict, when not blocked.
    pub reason: Option<Reason>,
}

impl Verdict {
    /// Reached and usable.
    pub fn ok() -> Self {
        Verdict {
            status: Status::Ok,
            check: None,
            message: None,
            evidence: SdkValue::Null,
            remedy: None,
            no_fix_reason: None,
            blocked_by: None,
            reason: None,
        }
    }

    #[cfg(unix)]
    /// Whether this finding prevents a dependent's own probe.
    pub(crate) fn blocks(&self, dependent: crate::node::kind::Kind) -> bool {
        use crate::node::kind::Kind::Workspace;
        match (self.check, dependent) {
            // Mount custody does not affect the Store reads used by dependents.
            (Some(super::probe::store::MOUNT_HOLDERS), _) => false,
            // An authenticated daemon still serves the in-memory Workspace registry.
            (Some(super::probe::daemon::SESSION), Workspace) => false,
            // No daemon runs to list a Workspace of an ended one.
            (Some(super::probe::daemon::ENDED), Workspace) => true,
            _ => self.status.blocks(),
        }
    }

    /// A finding of `status` by `check`, with no evidence yet.
    pub fn found(status: Status, check: &'static str, message: impl Into<String>) -> Self {
        Verdict {
            status,
            check: Some(check),
            message: Some(message.into()),
            ..Verdict::ok()
        }
    }

    /// `not_checked` because `by` blocks it.
    pub fn blocked(by: Blocked) -> Self {
        Verdict {
            status: Status::NotChecked,
            blocked_by: Some(by),
            ..Verdict::ok()
        }
    }

    /// `not_checked` for `reason`, naming `check` when one check was tried.
    pub fn unchecked(reason: Reason, check: Option<&'static str>) -> Self {
        Verdict {
            status: Status::NotChecked,
            check,
            reason: Some(reason),
            ..Verdict::ok()
        }
    }

    /// With `evidence`.
    pub fn evidence(mut self, evidence: SdkValue) -> Self {
        self.evidence = evidence;
        self
    }

    /// With `remedy` when it is proven, else with `no_fix` as the reason.
    pub fn remedy(mut self, remedy: Option<Remedy>, no_fix: impl Into<String>) -> Self {
        match remedy {
            Some(remedy) => self.remedy = Some(remedy),
            None => self.no_fix_reason = Some(no_fix.into()),
        }
        self
    }

    /// With no remedy, for `reason`.
    pub fn no_fix(mut self, reason: impl Into<String>) -> Self {
        self.no_fix_reason = Some(reason.into());
        self
    }
}

/// The worst status in a subtree, the node itself included, and how many
/// nodes have each status.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rollup {
    /// Counts in the order of [`Status::WORST_FIRST`].
    pub counts: [u32; 5],
}

impl Rollup {
    /// Counts one node of `status`.
    pub fn add(&mut self, status: Status) {
        let at = Status::WORST_FIRST.iter().position(|s| *s == status);
        self.counts[at.unwrap_or(0)] += 1;
    }

    /// Adds every count of `other`.
    pub fn merge(&mut self, other: &Rollup) {
        for (mine, theirs) in self.counts.iter_mut().zip(other.counts) {
            *mine += theirs;
        }
    }

    /// The worst status counted; `ok` when none.
    pub fn status(&self) -> Status {
        (Status::WORST_FIRST.into_iter().zip(self.counts))
            .find(|(_, count)| *count > 0)
            .map_or(Status::Ok, |(status, _)| status)
    }

    /// How many nodes have `status`.
    pub fn count(&self, status: Status) -> u32 {
        let at = Status::WORST_FIRST.iter().position(|s| *s == status);
        self.counts[at.unwrap_or(0)]
    }
}

/// `--fail-on`: the rollup status that makes the command exit 1.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FailOn {
    /// Never (the default).
    #[default]
    Never,
    /// An `error` anywhere.
    Error,
    /// A `warning` or worse.
    Warning,
    /// A `not_checked`, a `warning` or an `error`.
    NotChecked,
}

impl FailOn {
    /// Every choice, as the flag takes them.
    pub const ALL: [FailOn; 4] = [
        FailOn::Never,
        FailOn::Error,
        FailOn::Warning,
        FailOn::NotChecked,
    ];

    /// Its word.
    pub fn word(self) -> &'static str {
        match self {
            FailOn::Never => "never",
            FailOn::Error => "error",
            FailOn::Warning => "warning",
            FailOn::NotChecked => "not_checked",
        }
    }

    /// The choice whose word is `word`.
    pub fn named(word: &str) -> Option<FailOn> {
        Self::ALL.into_iter().find(|f| f.word() == word)
    }

    /// Whether a rollup of `status` makes the command exit 1.
    pub fn fails(self, status: Status) -> bool {
        match self {
            FailOn::Never => false,
            FailOn::Error => status.rank() >= Status::Error.rank(),
            FailOn::Warning => status.rank() >= Status::Warning.rank(),
            FailOn::NotChecked => status.rank() >= Status::NotChecked.rank(),
        }
    }
}
