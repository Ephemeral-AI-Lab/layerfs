//! `file.cp`: copy a path, a folder with everything in it, from the Branch
//! itself or from another Branch or Commit; one Commit.
use super::write::{COMMITTED, EXPECTED, UNCHANGED_SINCE};
use super::{guard, text};
use crate::dispatch::guard::scope::Rule;
use crate::dispatch::table::Kind::{Bool, Name, Project, Text};
use crate::dispatch::table::{a, call, opt, Call, MESSAGE};
use crate::dispatch::{Context, Policy};
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::data::file::{cp, FileCp};

/// Its table entry.
pub(crate) const CALL: Call = call(
    "file",
    "cp",
    &[
        a("project", Project),
        a("branch", Name),
        a("path", Text).redact_path(),
        a("to", Text).redact_path(),
    ],
    &[
        opt("from", Name).commit_id(),
        opt("overwrite", Bool),
        EXPECTED,
        UNCHANGED_SINCE,
        MESSAGE,
    ],
    "copy a path, a folder with everything in it; one Commit",
    run,
)
.scoped(Rule::File(&["path", "to"]))
.policy(Policy::Project("project"))
.saves()
.form(&COMMITTED);

/// Runs `file.cp`.
fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let request = FileCp {
        project: text(args, "project").unwrap_or_default(),
        branch: text(args, "branch").unwrap_or_default(),
        path: text(args, "path").unwrap_or_default(),
        to: text(args, "to").unwrap_or_default(),
        from: text(args, "from"),
        overwrite: args.get_bool("overwrite"),
        guard: guard(args),
    };
    let (home, events) = context.parts();
    cp(home, events, &request)
}
