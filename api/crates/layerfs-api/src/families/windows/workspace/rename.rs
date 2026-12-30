//! One non-replacing native Windows rename within a single UNC directory.
use crate::dispatch::table::{a, call, Call, Kind::Text};
use crate::dispatch::{Context, Form, Policy};
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;
use layerfs_workspace::route::send::WindowsCalls;

const FORM: Form = Form::of(&["outcome"], &[], &["outcome"]);

pub(super) const CALL: Call = call(
    "workspace",
    "rename",
    &[
        a("workspace", Text),
        a("relative", Text).redact_path(),
        a("new_name", Text).redact(),
    ],
    &[super::CONTROLLER],
    "rename a Windows UNC file or folder in place without replacing a sibling",
    run,
)
.form(&FORM)
.policy(Policy::Workspace("workspace"));

fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let text = |name: &str| args.get_text(name).unwrap_or_default();
    WindowsCalls::new(&context.home, args.get("controller")).rename(
        text("workspace"),
        text("relative"),
        text("new_name"),
    )
}
