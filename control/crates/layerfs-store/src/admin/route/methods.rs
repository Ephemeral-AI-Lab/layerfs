//! The Store methods the families run and the one translation of each to its
//! engine arguments: snake_case to the engine's camelCase, an absent option not
//! sent. The engine method is the 2.0 call's own name. Both routes send these
//! (in this process, or in a `store.call` frame to the Store's worker).
use crate::admin::route::call::classified_call;
use crate::admin::route::resolve::target;
use crate::data::branch::{BranchFork, BranchMerge, BranchPublish, BranchRemove};
use crate::data::commit::{CommitGet, CommitPage, DiffPage};
use crate::data::file::FileOp;
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::{with_next, Outcome};
use layerfs_home::reply::values::shown;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;

/// One page of a list: its size and position, each when sent.
#[derive(Clone, Copy, Debug, Default)]
pub struct Page {
    /// One-based `page`, mutually exclusive with `page_pos`.
    pub number: Option<i64>,
    /// `page_size`.
    pub size: Option<i64>,
    /// `page_pos`.
    pub pos: Option<i64>,
}

/// Which Branches one page of `branch.list` reads, by name.
#[derive(Clone, Copy, Debug, Default)]
pub struct Names<'a> {
    /// Only names that start with this.
    pub prefix: Option<&'a str>,
    /// No name that starts with this.
    pub exclude_prefix: Option<&'a str>,
    /// Only names after this one: where the page before ended.
    pub after: Option<&'a str>,
}

/// One Store method with its arguments.
pub enum StoreOp<'a> {
    /// Store-wide statistics (no project required): `store get --with
    /// stats`, the engine's Store-level method `store.stats`.
    Statistics,
    /// Entry counts at one project pin.
    ProjectStats(&'a crate::data::project::status::stats::ProjectStats),
    /// `project.hide_path`: hide one path from every node at or below its
    /// marker frontier.
    HidePath(&'a crate::data::project::hide_path::ProjectHidePath),
    /// `branch.get` and `branch.list`: the Branch `name`, or, without one, the
    /// first page of `page.size` Branches.
    ListBranches {
        /// The one Branch it lists.
        name: Option<&'a str>,
        /// The page.
        page: Page,
    },
    /// `branch.list`: one page of Branches by name.
    Branches {
        /// Which names.
        names: Names<'a>,
        /// The most rows.
        limit: i64,
    },
    /// `commit.list`: one page of a Branch's Commits.
    ListCommits(&'a CommitPage),
    /// `commit.get`: one Commit of the project.
    GetCommit(&'a CommitGet),
    /// `branch.fork`.
    Fork(&'a BranchFork),
    /// `branch.merge`.
    Merge(&'a BranchMerge),
    /// `branch.publish`.
    Publish(&'a BranchPublish),
    /// `branch.remove`.
    BranchRemove(&'a BranchRemove),
    /// `commit.diff`: one page of the paths that differ.
    Diff(&'a DiffPage),
    /// One `file.*` method of the `file` family.
    File(&'a FileOp),
}

/// The engine's arguments, built in order; an absent value is not sent.
#[derive(Default)]
pub(crate) struct Args(pub(crate) Vec<(String, SdkValue)>);

impl Args {
    pub(crate) fn put(&mut self, name: &str, value: SdkValue) -> &mut Self {
        self.0.push((name.to_owned(), value));
        self
    }

    pub(crate) fn text(&mut self, name: &str, value: &str) -> &mut Self {
        self.put(name, SdkValue::text(value))
    }

    pub(crate) fn opt(&mut self, name: &str, value: Option<&str>) -> &mut Self {
        match value {
            Some(value) => self.text(name, value),
            None => self,
        }
    }

    /// A JSON value; null is not sent.
    fn json(&mut self, name: &str, value: Option<&SdkValue>) -> &mut Self {
        match value {
            Some(SdkValue::Null) | None => self,
            Some(value) => self.put(name, value.clone()),
        }
    }

    pub(crate) fn int(&mut self, name: &str, value: Option<i64>) -> &mut Self {
        match value {
            Some(value) => self.put(name, SdkValue::Int(value)),
            None => self,
        }
    }

    pub(crate) fn boolean(&mut self, name: &str, value: Option<bool>) -> &mut Self {
        match value {
            Some(value) => self.put(name, SdkValue::Bool(value)),
            None => self,
        }
    }
    /// The snapshot a read names: its Branch, or the Commit when given.
    pub(crate) fn at(&mut self, branch: &str, commit: Option<&str>) -> &mut Self {
        self.text("branch", branch).opt("commit", commit)
    }
}

impl StoreOp<'_> {
    /// The engine method: the 2.0 call's own name (`branch.get` sends
    /// `branch.list` with the name; `store get --with stats` sends the
    /// Store-level `store.stats`). It is sent to the Store, in this process
    /// or in a worker's `store.call` frame.
    pub fn method(&self) -> &'static str {
        match self {
            Self::Statistics => "store.stats",
            Self::ProjectStats(_) => "project.stats",
            Self::HidePath(_) => "project.hide_path",
            Self::ListBranches { .. } | Self::Branches { .. } => "branch.list",
            Self::ListCommits(_) => "commit.list",
            Self::GetCommit(_) => "commit.get",
            Self::Fork(_) => "branch.fork",
            Self::Merge(_) => "branch.merge",
            Self::Publish(_) => "branch.publish",
            Self::BranchRemove(_) => "branch.remove",
            Self::Diff(_) => "commit.diff",
            Self::File(op) => op.method,
        }
    }

    /// Whether this Store operation mutates project or Store state (and thus settles torn inits).
    pub fn is_write(&self) -> bool {
        self.write_access() == Some(true)
    }

    // Routing must distinguish an unknown file method from a known read.
    pub(super) fn write_access(&self) -> Option<bool> {
        match self {
            Self::HidePath(_)
            | Self::Fork(_)
            | Self::Merge(_)
            | Self::Publish(_)
            | Self::BranchRemove(_) => Some(true),
            Self::File(op) => match op.method {
                "file.apply" | "file.cp" | "file.edit" | "file.mkdir" | "file.mv" | "file.rm"
                | "file.write" => Some(true),
                "file.read" | "file.stat" | "file.list" | "file.glob" | "file.grep"
                | "file.history" | "file.blame" => Some(false),
                _ => None,
            },
            Self::Statistics
            | Self::ProjectStats(_)
            | Self::ListBranches { .. }
            | Self::Branches { .. }
            | Self::ListCommits(_)
            | Self::GetCommit(_)
            | Self::Diff(_) => Some(false),
        }
    }

    /// The engine's arguments, without the project (the route adds it).
    pub fn engine_args(&self) -> Vec<(String, SdkValue)> {
        let mut args = Args::default();
        match self {
            Self::Statistics => &mut args,
            Self::ProjectStats(r) => args
                .at(&r.branch, r.at.as_deref())
                .opt("path", r.path.as_deref()),
            Self::HidePath(r) => args.text("path", &r.path),
            Self::ListBranches { name, page } => args.opt("name", *name).int("limit", page.size),
            Self::Branches { names, limit } => args
                .opt("prefix", names.prefix)
                .opt("excludePrefix", names.exclude_prefix)
                .opt("after", names.after)
                .int("limit", Some(*limit)),
            Self::ListCommits(r) => args
                .text("branch", &r.branch)
                .opt("at", r.at.as_deref())
                .opt("after", r.after.as_deref())
                .int("limit", Some(r.limit)),
            Self::GetCommit(r) => args
                .opt("commit", r.commit.as_deref())
                .opt("attempt", r.attempt.as_deref())
                .opt("branch", r.branch.as_deref()),
            Self::Fork(r) => args
                .text("name", &r.name)
                .opt("from", r.from.as_deref())
                .opt("at", r.at.as_deref()),
            Self::Merge(r) => args
                .text("branch", &r.branch)
                .text("with", &r.from)
                .opt("name", r.into.as_deref())
                .opt("expected", r.expected.as_deref())
                .opt("message", r.message.as_deref())
                .opt("caller", r.caller.as_deref())
                .json("units", r.units.as_ref()),
            Self::Publish(r) => args
                .text("branch", &r.branch)
                .opt("at", r.at.as_deref())
                .opt("expected", r.expected.as_deref())
                .boolean("force", r.force),
            Self::BranchRemove(r) => args.text("branch", &r.branch),
            Self::Diff(r) => {
                args.opt("ref", r.reference.as_deref())
                    .opt("from", r.from.as_deref())
                    .opt("path", r.path.as_deref())
                    .boolean("hunks", Some(r.hunks))
                    .opt("after", r.after.as_deref())
                    .int("limit", Some(r.limit));
                match &r.pins {
                    Some((to, from)) => args
                        .boolean("pinned", Some(true))
                        .text("pinTo", to)
                        .opt("pinFrom", from.as_deref()),
                    None => &mut args,
                }
            }
            Self::File(op) => return op.args.clone(),
        };
        args.0
    }
}

/// Runs `op` on the Store of `project`.
pub(crate) fn on_project(
    home: &Path,
    events: &mut Events<'_>,
    project: &str,
    op: StoreOp<'_>,
) -> Outcome {
    let target = target(home, project)?;
    let access = op.write_access();
    if access == Some(true)
        && matches!(
            crate::data::project::record::settle::settle_project(
                home,
                &target.store,
                &target.project,
            )?,
            crate::data::project::record::settle::SettleOutcome::RemovedEntry
        )
    {
        return Err(layerfs_home::reply::outcome::refused(
            "NoSuchProject",
            format!("no project {project}"),
        ));
    }
    classified_call(home, events, &target, &op, access)
}

/// `refusal` with the fields its caller's next call needs, flat beside it
/// (call surface 2.0): the head a write expected, as `commit`, on a moved
/// head; how many Commits a prefix matches, as `matches`; and a merge's
/// [`conflicts`].
pub(crate) fn next_fields(refusal: SdkRefusal) -> SdkRefusal {
    let mut refusal = refusal;
    let detail = refusal.detail.clone();
    let carried = [
        ("HeadMoved", "head", "commit"),
        ("InvalidInput", "matches", "matches"),
        ("AmbiguousMatch", "matches", "matches"),
    ];
    for (code, held, next) in carried {
        if let (true, Some(value)) = (refusal.code == code, detail.get(held)) {
            refusal = with_next(refusal, next, value.clone());
        }
    }
    match refusal.code == "Conflict" && detail.get("conflicts").is_some() {
        true => conflicts(refusal),
        false => refusal,
    }
}

/// A path `Conflict` (a merge's, or a file write's over a moved head) with
/// what the caller needs next, as a Workspace Commit's carries it (RC-A
/// F1): the head of the Branch written to as `commit`, the first 20
/// conflicting paths as `conflicts`, and `conflicts_count` only when that
/// list was cut. A merge's engine conflict objects stay in `detail`.
fn conflicts(refusal: SdkRefusal) -> SdkRefusal {
    let detail = &refusal.detail;
    let head = match detail.get("sources") {
        // a merge: the Branch merged into is its first source
        Some(SdkValue::List(sources)) => sources.first().and_then(|side| side.get("node")),
        _ => detail.get("head"),
    };
    let head = head.cloned().unwrap_or_default();
    let text = |value: &SdkValue| match value {
        SdkValue::Text(_) => Some(value.clone()),
        _ => value.get("path").cloned(),
    };
    let paths: Vec<SdkValue> = match detail.get("paths").or(detail.get("conflicts")) {
        Some(SdkValue::List(paths)) => paths.iter().filter_map(text).collect(),
        _ => Vec::new(),
    };
    let total = detail.get_int("total").map_or(0, |total| total as usize);
    let (paths, count) = shown(paths, total, false);
    let refusal = with_next(refusal, "commit", head);
    let refusal = with_next(refusal, "conflicts", paths);
    match count {
        SdkValue::Null => refusal,
        count => with_next(refusal, "conflicts_count", count),
    }
}
