//! Fork an existing native project's Branch using the shared resolver.
use crate::dispatch::guard::scope::Rule;
use crate::dispatch::table::{
    a, call, opt, Call,
    Kind::{Name, Project},
};
use crate::dispatch::{Context, Form, Policy};
use layerfs_home::{names::ProjectRef, reply::outcome::Outcome};
use layerfs_protocol::sdk::SdkValue;

const FORM: Form = Form::of(
    &["commit"],
    &[],
    &["commit", "outcome", "branch", "base", "root"],
);

pub(crate) fn calls() -> crate::dispatch::Calls {
    &[CALL]
}

pub(crate) const CALL: Call = call(
    "branch",
    "fork",
    &[
        a("project", Project),
        a("name", Name),
        opt("from", Name).commit_id(),
    ],
    &[opt("at", Name).commit_id()],
    "a new Branch from another Branch's head, or from a Commit",
    run,
)
.scoped(Rule::BranchFork)
.policy(Policy::Project("project"))
.saves()
.form(&FORM)
.agent();

fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let project = ProjectRef::parse(args.get_text("project").unwrap_or_default())?;
    layerfs_store::backend::sqlite::fork(
        &context.home,
        &project,
        args.get_text("name").unwrap_or_default(),
        args.get_text("from"),
        args.get_text("at"),
    )
}
