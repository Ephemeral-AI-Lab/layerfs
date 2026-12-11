//! Full audit of a project's rows and live head closure.
use crate::dispatch::answer::verify;
use crate::dispatch::table::{a, call, phase, Call, Kind::Project, PROGRESS};
use crate::dispatch::Context;
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_protocol::sdk::SdkValue;

pub(crate) const CALL: Call = call(
    "project",
    "verify",
    &[a("project", Project)],
    &[PROGRESS],
    "audit the project's history and the objects its live heads reach",
    run,
)
.reads()
.unopened()
.form(&verify::PROJECT)
.phases(&[phase("physical"), phase("structural"), phase("content")]);

fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let project = args.get_text("project").unwrap_or_default();
    let (store, project) = project.split_once('/').ok_or_else(|| {
        refused(
            "InvalidInput",
            "use a project name in the form store/project",
        )
    })?;
    verify::run(context, store, Some(project))
}
