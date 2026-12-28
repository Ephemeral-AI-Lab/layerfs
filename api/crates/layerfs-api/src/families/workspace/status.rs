//! `workspace.status`: a Workspace's uncommitted changes, and whether its
//! Branch moved.
#[cfg(unix)]
use crate::dispatch::guard::scope::{bound_workspaces, Rule};
#[cfg(windows)]
use crate::dispatch::table::Kind::Bool;
use crate::dispatch::table::Kind::Text;
use crate::dispatch::table::{a, call, opt, Call};
use crate::dispatch::{Context, Form, Part};
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;
#[cfg(unix)]
use layerfs_workspace::answers::status as answered;
use layerfs_workspace::route::send::status;
#[cfg(unix)]
use layerfs_workspace::route::send::StatusRequest;

#[cfg(unix)]
/// One change; a file is the usual `type`.
const CHANGE: Form = Form::of(&["path", "change"], &["type"], &["path", "change", "type"])
    .usual(&[("type", "file")]);
#[cfg(unix)]
/// The overlay's own counts.
const OVERLAY: Form = Form::of(&[], &[], &["inode_count", "entry_count"]);
#[cfg(unix)]
const FORM: Form = Form::of(
    &["changes"],
    &[
        "changes_count",
        "partial",
        "branch_moved",
        "state",
        "op",
        "reason",
        "fix",
    ],
    &[
        "changes",
        "changes_count",
        "partial",
        "branch_moved",
        "state",
        "op",
        "reason",
        "fix",
        "branch",
        "commit",
        "base_layer",
        "branch_head",
        "activity",
        "overlay",
        "pending_merge",
        "writeback",
        "drain",
    ],
)
.parts(&[
    ("changes", Part::Rows(&CHANGE)),
    ("overlay", Part::Rows(&OVERLAY)),
]);

#[cfg(unix)]
/// Its table entry.
pub(crate) const CALL: Call = call(
    "workspace",
    "status",
    &[a("workspace", Text)],
    &[opt("path", Text).redact_path()],
    "a Workspace's uncommitted changes, and whether its Branch moved",
    run,
)
.reads()
.form(&FORM)
.agent()
.scoped(Rule::Workspace);

#[cfg(unix)]
/// Runs `workspace.status`.
fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let ws = args.get_text("workspace").unwrap_or("").to_owned();
    let request = StatusRequest {
        ws: ws.clone(),
        path: args.get_text("path").map(str::to_owned),
        after: None,
        limit: None,
        scope: bound_workspaces(args),
    };
    let (home, events) = context.parts();
    Ok(answered(&status(home, events, &request)?, &ws))
}

#[cfg(windows)]
const OVERLAY: Form = Form::of(&[], &[], &["inodes", "entries", "pending_merge"]);
#[cfg(windows)]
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

#[cfg(windows)]
pub(crate) const CALL: Call = call(
    "workspace",
    "status",
    &[a("workspace", Text)],
    &[opt("observe_unc", Bool), super::CONTROLLER],
    "inspect the Windows binding and optionally count UNC UMNT replies",
    run,
)
.reads()
.form(&FORM);

#[cfg(windows)]
fn run(_: &mut Context<'_>, args: &SdkValue) -> Outcome {
    status(
        args.get_text("controller").unwrap_or_default(),
        args.get_text("workspace").unwrap_or_default(),
        args.get_bool("observe_unc"),
    )
}
