//! Offer a native Windows export. Its private path is detail-only.
use crate::dispatch::table::Kind::{Bool, Name, Project};
use crate::dispatch::table::{a, call, opt, Call};
use crate::dispatch::{Context, Form, Policy};
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_protocol::sdk::SdkValue;
use layerfs_workspace::route::send::WindowsCalls;

const FORM: Form = Form::of(
    &["workspace", "namespace", "mount", "outcome", "read_only"],
    &[],
    &[
        "workspace",
        "namespace",
        "mount",
        "outcome",
        "read_only",
        "branch",
        "commit",
        "base_layer",
        "root",
        "id",
        "path",
        "port",
    ],
);

pub(super) const CALL: Call = call(
    "workspace",
    "mount",
    &[a("project", Project), a("branch", Name)],
    &[
        opt("host", Bool).required(),
        opt("writable", Bool),
        super::CONTROLLER,
    ],
    "offer a Windows UNC export (read only by default, private path in --detail)",
    run,
)
.form(&FORM)
.policy(Policy::Mount("sandbox", "project"));

fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    if !args.get_bool("host") {
        return Err(refused(
            "InvalidInput",
            "a native Windows export requires --host",
        ));
    }
    WindowsCalls::new(&context.home, args.get("controller")).mount(
        args.get_text("project").unwrap_or_default(),
        args.get_text("branch").unwrap_or_default(),
        args.get_bool("writable"),
    )
}
