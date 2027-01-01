//! `workspace.status`: a Workspace's uncommitted changes, and whether its
//! Branch moved.
use crate::dispatch::guard::scope::{bound_workspaces, Rule};
use crate::dispatch::table::Kind::Text;
use crate::dispatch::table::{a, call, opt, Call};
use crate::dispatch::{Context, Form, Part};
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_workspace::answers::status as answered;
use layerfs_workspace::route::send::{status, StatusRequest};

/// One change; a file is the usual `type`.
const CHANGE: Form = Form::of(&["path", "change"], &["type"], &["path", "change", "type"])
    .usual(&[("type", "file")]);
/// The overlay's own counts.
const OVERLAY: Form = Form::of(&[], &[], &["inode_count", "entry_count"]);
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
        "warning",
        "published",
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
        "warning",
        "published",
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

/// Checks the `path` of `workspace.status` and `workspace.changes`, a folder
/// from the Workspace's root as the daemon matches it: with every `/` at its
/// ends trimmed (none left is the root), a part that no name can be (empty,
/// `.`, `..`, over 255 bytes, or with a NUL or `\`, as `PathName` refuses)
/// names no folder a change can be under, so it is refused, not answered
/// with no changes (#1646).
pub(super) fn check_path(path: Option<&str>) -> Result<(), SdkRefusal> {
    let folder = path.unwrap_or("").trim_matches('/');
    let unmatched = |part: &str| {
        matches!(part, "" | "." | "..") || part.len() > 255 || part.contains(['\0', '\\'])
    };
    if folder.is_empty() || !folder.split('/').any(unmatched) {
        return Ok(());
    }
    Err(refused(
        "InvalidInput",
        "`path` is a folder from the Workspace's root, such as `src` or `/src/lib`, whose parts are names: not empty, `.` or `..`, at most 255 bytes, with no NUL or `\\`",
    ))
}

/// Runs `workspace.status`.
fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let ws = args.get_text("workspace").unwrap_or("").to_owned();
    check_path(args.get_text("path"))?;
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
