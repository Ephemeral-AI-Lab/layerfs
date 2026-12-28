//! `workspace.unmount`: end a Workspace.
#[cfg(unix)]
use crate::dispatch::guard::scope::{bound_workspaces, Rule};
use crate::dispatch::table::Kind::{Bool, Text};
use crate::dispatch::table::{a, call, opt, Call};
use crate::dispatch::{Context, Form};
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;
#[cfg(unix)]
use layerfs_workspace::answers::unmounted;
use layerfs_workspace::route::send::unmount;
#[cfg(unix)]
use layerfs_workspace::route::send::UnmountRequest;

#[cfg(unix)]
const FORM: Form = Form::of(
    &["ok"],
    &[],
    &["ok", "outcome", "abort", "detach", "cleanup"],
);

#[cfg(unix)]
/// Its table entry.
pub(crate) const CALL: Call = call(
    "workspace",
    "unmount",
    &[a("workspace", Text)],
    &[opt("discard", Bool), opt("force", Bool)],
    "end a Workspace",
    run,
)
.form(&FORM)
.scoped(Rule::Workspace);

#[cfg(unix)]
/// Runs `workspace.unmount`.
fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let request = UnmountRequest {
        ws: args.get_text("workspace").unwrap_or("").to_owned(),
        discard: args.get("discard").map(|_| args.get_bool("discard")),
        force: args.get("force").map(|_| args.get_bool("force")),
        scope: bound_workspaces(args),
    };
    let (home, events) = context.parts();
    Ok(unmounted(&unmount(home, events, &request)?))
}

#[cfg(windows)]
const FORM: Form = Form::of(
    &["outcome", "unmounted"],
    &["cleanup"],
    &["outcome", "unmounted", "cleanup"],
);
#[cfg(windows)]
pub(crate) const CALL: Call = call(
    "workspace",
    "unmount",
    &[a("workspace", Text)],
    &[opt("confirm_unc_closed", Bool), super::CONTROLLER],
    "end a clean Workspace, or drain just the verified export with --confirm-unc-closed",
    run,
)
.form(&FORM);

#[cfg(windows)]
fn run(_: &mut Context<'_>, args: &SdkValue) -> Outcome {
    unmount(
        args.get_text("controller").unwrap_or_default(),
        args.get_text("workspace").unwrap_or_default(),
        args.get_bool("confirm_unc_closed"),
    )
}
