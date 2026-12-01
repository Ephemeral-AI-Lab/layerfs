//! `project.prune`: remove a project's home entry that has no record.
use crate::dispatch::table::Kind::Project;
use crate::dispatch::table::{a, call, Call};
use crate::dispatch::{Context, Form};
use layerfs_protocol::sdk::SdkValue;
use layerfs_home::names::ProjectRef;
use layerfs_home::reply::outcome::Outcome;

/// `{ok:true}`, with what was removed in the long form.
const FORM: Form = Form::of(&["ok"], &[], &["ok", "outcome", "project", "store"]);

/// Its table entry.
pub(crate) const CALL: Call = call(
    "project",
    "prune",
    &[a("project", Project)],
    &[],
    "remove a project's home entry that has no record",
    run,
)
.form(&FORM);

/// Runs `project.prune`.
fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let project = ProjectRef::parse(args.get_text("project").unwrap_or(""))?;
    layerfs_store::data::project::with_users::prune(&context.home, &project)
}
