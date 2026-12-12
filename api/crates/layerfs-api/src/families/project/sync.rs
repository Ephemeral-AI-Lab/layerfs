//! `project.sync`: commit a checked-out folder's changes back to its Branch,
//! with no kernel mount.
use crate::dispatch::table::Kind::{Name, Project, Text};
use crate::dispatch::table::{a, call, opt, Call, MESSAGE};
use crate::dispatch::{Context, Form};
use layerfs_home::names::ProjectRef;
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::data::project::checkout::{sync, ProjectSync};

const FORM: Form = Form::of(
    &["commit"],
    &["unchanged", "changes", "branch", "base"],
    &["commit", "unchanged", "changes", "branch", "base"],
);

/// Its table entry.
pub(crate) const CALL: Call = call(
    "project",
    "sync",
    &[a("project", Project), a("directory", Text)],
    &[opt("branch", Name), opt("base", Name).commit_id(), MESSAGE],
    "commit a checked-out folder's changes back to its Branch, with no mount",
    run,
)
.saves()
.form(&FORM);

/// Runs `project.sync`.
fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let text = |name: &str| args.get_text(name).map(str::to_owned);
    let request = ProjectSync {
        project: ProjectRef::parse(args.get_text("project").unwrap_or(""))?,
        directory: text("directory").unwrap_or_default(),
        branch: text("branch"),
        base: text("base"),
        message: text("message"),
        caller: text(crate::dispatch::CALLER),
    };
    let (home, events) = context.parts();
    sync(home, events, &request)
}
