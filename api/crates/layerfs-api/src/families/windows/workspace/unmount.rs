//! Destroy a closed Workspace or confirm closure of its UNC export.
use crate::dispatch::table::Kind::{Bool, Text};
use crate::dispatch::table::{a, call, opt, Call};
use crate::dispatch::{Context, Form};
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;
use layerfs_workspace::route::send::WindowsCalls;

const FORM: Form = Form::of(
    &["outcome", "unmounted"],
    &["cleanup"],
    &["outcome", "unmounted", "cleanup"],
);

pub(super) const CALL: Call = call(
    "workspace",
    "unmount",
    &[a("workspace", Text)],
    &[opt("confirm_unc_closed", Bool), super::CONTROLLER],
    "destroy the closed Workspace and lose uncommitted edits, or only drain with --confirm-unc-closed",
    run,
)
.form(&FORM);

fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    WindowsCalls::new(&context.home, args.get("controller")).unmount(
        args.get_text("workspace").unwrap_or_default(),
        args.get_bool("confirm_unc_closed"),
    )
}
