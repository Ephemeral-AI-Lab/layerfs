//! Initialize an empty directory for the native NFS route.
use crate::dispatch::table::{
    a, call, opt, Call,
    Kind::{Int, Project, Text},
};
use crate::dispatch::{Context, Form, Policy};
use layerfs_home::{names::ProjectRef, reply::outcome::Outcome};
use layerfs_protocol::sdk::SdkValue;

const FORM: Form = Form::of(
    &["commit"],
    &["unchanged"],
    &[
        "commit",
        "unchanged",
        "outcome",
        "project",
        "store",
        "engine",
        "machine",
        "root",
        "created_at",
    ],
);

pub(crate) fn calls() -> crate::dispatch::Calls {
    &[CALL]
}

const CALL: Call = call(
    "project",
    "init",
    &[a("project", Project), a("folder", Text)],
    &[opt("timeout", Int)],
    "initialize an empty local directory as a new project",
    run,
)
.policy(Policy::Project("project"))
.form(&FORM);
fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let project = ProjectRef::parse(args.get_text("project").unwrap_or_default())?;
    layerfs_store::backend::sqlite::init(
        &context.home,
        &project,
        args.get_text("folder").unwrap_or_default(),
        args.get_int("timeout"),
    )
}
