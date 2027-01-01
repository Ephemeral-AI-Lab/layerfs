//! `workspace.unmount`: destroy a Workspace, stop its commands and lose uncommitted changes.
use crate::dispatch::guard::scope::{bound_workspaces, Rule};
use crate::dispatch::table::Kind::Text;
use crate::dispatch::table::{a, call, Call};
use crate::dispatch::{Context, Form};
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;
use layerfs_workspace::answers::unmounted;
use layerfs_workspace::route::send::{unmount, UnmountRequest};

const FORM: Form = Form::of(
    &["ok", "outcome", "warning"],
    &["abort", "detach", "cleanup", "commit"],
    &[
        "ok", "outcome", "abort", "detach", "cleanup", "commit", "warning",
    ],
);

/// Its table entry.
pub(crate) const CALL: Call = call(
    "workspace",
    "unmount",
    &[a("workspace", Text)],
    &[],
    "stop commands and permanently destroy the Workspace and its uncommitted changes",
    run,
)
.form(&FORM)
.scoped(Rule::Workspace);

/// Runs `workspace.unmount`.
fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let request = UnmountRequest {
        ws: args.get_text("workspace").unwrap_or("").to_owned(),
        scope: bound_workspaces(args),
    };
    let (home, events) = context.parts();
    Ok(unmounted(&unmount(home, events, &request)?))
}
