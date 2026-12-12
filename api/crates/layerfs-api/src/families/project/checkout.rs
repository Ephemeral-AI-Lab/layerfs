//! `project.checkout`: a Branch's committed tree as an ordinary folder, with
//! no kernel mount, recorded so `project sync` can commit it back.
use crate::dispatch::table::Kind::{Name, Project, Text};
use crate::dispatch::table::{a, call, opt, Call};
use crate::dispatch::{Context, Form};
use layerfs_home::names::ProjectRef;
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::data::project::checkout::{checkout, ProjectCheckout};

const FORM: Form = Form::of(
    &["directory", "branch", "commit"],
    &["project", "file_count", "size"],
    &[
        "directory",
        "project",
        "branch",
        "commit",
        "file_count",
        "size",
    ],
);

/// Its table entry.
pub(crate) const CALL: Call = call(
    "project",
    "checkout",
    &[a("project", Project), a("directory", Text)],
    &[opt("branch", Name), opt("at", Name).commit_id()],
    "check a Branch out into an ordinary folder, with no mount, for project sync",
    run,
)
.form(&FORM);

/// Runs `project.checkout`.
fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let text = |name: &str| args.get_text(name).map(str::to_owned);
    let request = ProjectCheckout {
        project: ProjectRef::parse(args.get_text("project").unwrap_or(""))?,
        directory: text("directory").unwrap_or_default(),
        branch: text("branch"),
        at: text("at"),
    };
    let (home, events) = context.parts();
    checkout(home, events, &request)
}
