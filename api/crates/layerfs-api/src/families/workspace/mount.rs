//! `workspace.mount`: mount a project's Branch in a Sandbox (records layout
//! 4: the mount starts the project's Store daemon there when none runs).
use crate::dispatch::guard::scope::Rule;
use crate::dispatch::table::Kind::{Bool, Name, Project};
use crate::dispatch::table::{a, call, opt, Call};
use crate::dispatch::{Context, Form, Policy};
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;
use layerfs_workspace::answers::mounted;
use layerfs_workspace::route::send::{mount, MountRequest};

const FORM: Form = Form::of(
    &["workspace", "path"],
    &[],
    &[
        "workspace",
        "path",
        "outcome",
        "branch",
        "commit",
        "base_layer",
        "root",
        "id",
        "namespace",
    ],
);

/// Its table entry.
pub(crate) const CALL: Call = call(
    "workspace",
    "mount",
    &[a("project", Project), a("branch", Name)],
    &[
        opt("sandbox", Name).required(),
        opt("name", Name),
        opt("writeback", Bool),
    ],
    "mount a project's Branch in a Sandbox",
    run,
)
.form(&FORM)
.scoped(Rule::WorkspaceMount)
.policy(Policy::Mount("sandbox", "project"));

/// Runs `workspace.mount`: the handle `<sandbox>:<name>`, the name the
/// Branch's own made valid when none is given; `writeback` mounts it with
/// the kernel's writeback cache. `sandbox` (required) names where it
/// mounts.
fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let text = |name: &str| args.get_text(name).map(str::to_owned);
    let request = MountRequest {
        project: text("project").unwrap_or_default(),
        sandbox: text("sandbox").unwrap_or_default(),
        branch: text("branch"),
        name: text("name"),
        writeback: args.get_bool("writeback"),
    };
    let (home, events) = context.parts();
    Ok(mounted(&mount(home, events, &request)?))
}
