//! `workspace.commit`: commit a Workspace's changes to its Branch.
use crate::dispatch::guard::scope::{bound_workspaces, Rule};
use crate::dispatch::table::Kind::{Bool, Name, Text};
use crate::dispatch::table::{a, call, opt, phase, Call, MESSAGE, PROGRESS};
use crate::dispatch::{Context, Form, Policy};
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::route::machine::Message;
use layerfs_workspace::answers::committed;
use layerfs_workspace::route::send::{commit, CommitRequest};

const FORM: Form = Form::of(
    &["commit"],
    &[
        "unchanged",
        "merged",
        "overwritten",
        "overwritten_count",
        "displaced",
        "warning",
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
        "warning",
        "timings",
    ],
)
.parts(&[("overwritten", crate::dispatch::Part::Scalars("path"))]);

/// Its table entry.
pub(crate) const CALL: Call = call(
    "workspace",
    "commit",
    &[a("workspace", Text)],
    &[
        MESSAGE,
        opt("expected", Name).commit_id(),
        opt("attempt", Name),
        opt("force", Bool),
        PROGRESS,
    ],
    "commit a Workspace's changes to its Branch",
    run,
)
.form(&FORM)
.phases(&[phase("commit")])
.agent()
.scoped(Rule::Workspace)
.policy(Policy::Workspace("workspace"))
.saves();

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
        attempt: args.get_text("attempt").map(str::to_owned),
        caller: args.get_text(crate::dispatch::CALLER).map(str::to_owned),
        detail: context.detail(),
        scope: bound_workspaces(args),
    };
    let (home, events) = context.parts();
    Ok(committed(&commit(home, events, &request)?))
}
