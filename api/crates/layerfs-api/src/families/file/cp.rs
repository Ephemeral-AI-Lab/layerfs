//! `file.cp`: copy a path, a folder with everything in it; one Commit.
use super::write::{COMMITTED, EXPECTED, UNCHANGED_SINCE};
use super::{guard, text};
use crate::dispatch::guard::scope::Rule;
use crate::dispatch::table::Kind::{Name, Project, Text};
use crate::dispatch::table::{a, call, Call, MESSAGE};
use crate::dispatch::{Context, Policy};
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::data::file::{cp, FileMv};

/// Its table entry.
pub(crate) const CALL: Call = call(
    "file",
    "cp",
    &[
        a("project", Project),
        a("branch", Name),
        a("from", Text).redact_path(),
        a("to", Text).redact_path(),
    ],
    &[EXPECTED, UNCHANGED_SINCE, MESSAGE],
    "copy a path, a folder with everything in it; one Commit",
    run,
)
.scoped(Rule::File(&["from", "to"]))
.policy(Policy::Project("project"))
.saves()
.form(&COMMITTED);

/// Runs `file.cp`.
fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let request = FileMv {
        project: text(args, "project").unwrap_or_default(),
        branch: text(args, "branch").unwrap_or_default(),
        from: text(args, "from").unwrap_or_default(),
        to: text(args, "to").unwrap_or_default(),
        guard: guard(args),
    };
    let (home, events) = context.parts();
    cp(home, events, &request)
}
