//! `workspace.commit`: commit a Workspace's changes to its Branch.
#[cfg(unix)]
use crate::dispatch::guard::scope::{bound_workspaces, Rule};
#[cfg(unix)]
use crate::dispatch::table::opt;
use crate::dispatch::table::Kind::Text;
#[cfg(unix)]
use crate::dispatch::table::Kind::{Bool, Name};
use crate::dispatch::table::{a, call, Call, MESSAGE};
use crate::dispatch::{Context, Form, Policy};
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;
#[cfg(unix)]
use layerfs_sandbox::route::machine::Message;
use layerfs_workspace::answers::committed;
use layerfs_workspace::route::send::commit;
#[cfg(unix)]
use layerfs_workspace::route::send::CommitRequest;

const FORM: Form = Form::of(
    &["commit"],
    &[
        "unchanged",
        "merged",
        "overwritten",
        "overwritten_count",
        "displaced",
    ],
    &[
        "commit",
        "unchanged",
        "merged",
        "overwritten",
        "overwritten_count",
        "outcome",
        "branch",
        "parent",
        "root",
        "message",
        "created_at",
        "merged_from",
        "displaced",
        "timings",
    ],
)
.parts(&[("overwritten", crate::dispatch::Part::Scalars("path"))]);

#[cfg(unix)]
/// Its table entry.
pub(crate) const CALL: Call = call(
    "workspace",
    "commit",
    &[a("workspace", Text)],
    &[
        MESSAGE,
        opt("expected", Name).commit_id(),
        opt("force", Bool),
    ],
    "commit a Workspace's changes to its Branch",
    run,
)
.form(&FORM)
.agent()
.scoped(Rule::Workspace)
.policy(Policy::Workspace("workspace"))
.saves();

#[cfg(unix)]
/// Runs `workspace.commit`.
fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let request = CommitRequest {
        ws: args.get_text("workspace").unwrap_or("").to_owned(),
        // a missing message is null
        message: match Message::read(args.get("message")) {
            Message::Absent => Message::Null,
            message => message,
        },
        force: args.get("force").map(|_| args.get_bool("force")),
        expected: args.get_text("expected").map(str::to_owned),
        caller: args.get_text(crate::dispatch::CALLER).map(str::to_owned),
        detail: context.detail(),
        scope: bound_workspaces(args),
    };
    let (home, events) = context.parts();
    Ok(committed(&commit(home, events, &request)?))
}

#[cfg(windows)]
pub(crate) const CALL: Call = call(
    "workspace",
    "commit",
    &[a("workspace", Text)],
    &[MESSAGE, super::CONTROLLER],
    "commit after verified closure or with all quiesced writers in controller flush_files",
    run,
)
.form(&FORM)
.policy(Policy::Workspace("workspace"))
.saves();

#[cfg(windows)]
fn run(_: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let answer = commit(
        args.get_text("controller").unwrap_or_default(),
        args.get_text("workspace").unwrap_or_default(),
        args.get_text("message"),
        args.get_text(crate::dispatch::CALLER),
    )?;
    Ok(committed(&answer))
}
