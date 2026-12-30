//! Inspect the native binding and any observed UNC unmount replies.
use crate::dispatch::table::Kind::{Bool, Text};
use crate::dispatch::table::{a, call, opt, Call};
use crate::dispatch::{Context, Form, Part};
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;
use layerfs_workspace::route::send::WindowsCalls;

const OVERLAY: Form = Form::of(&[], &[], &["inodes", "entries", "pending_merge"]);

const FORM: Form = Form::of(
    &["workspace", "activity", "commit"],
    &["umnt_replies"],
    &[
        "workspace",
        "activity",
        "commit",
        "namespace",
        "branch",
        "overlay",
        "umnt_replies",
    ],
)
.parts(&[("overlay", Part::Rows(&OVERLAY))]);

pub(super) const CALL: Call = call(
    "workspace",
    "status",
    &[a("workspace", Text)],
    &[opt("observe_unc", Bool), super::CONTROLLER],
    "inspect the Windows binding and optionally count UNC UMNT replies",
    run,
)
.reads()
.form(&FORM);

fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    WindowsCalls::new(&context.home, args.get("controller")).status(
        args.get_text("workspace").unwrap_or_default(),
        args.get_bool("observe_unc"),
    )
}
