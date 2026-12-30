//! Commit after the controller has accounted for writers.
use crate::dispatch::table::Kind::{Name, Text};
use crate::dispatch::table::{a, call, opt, Call, MESSAGE};
use crate::dispatch::{Context, Form, Policy};
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;
use layerfs_workspace::answers::committed;
use layerfs_workspace::route::send::WindowsCalls;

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
        "attempt",
        "merged_from",
        "displaced",
        "warning",
        "timings",
    ],
)
.parts(&[("overwritten", crate::dispatch::Part::Scalars("path"))]);

pub(super) const CALL: Call = call(
    "workspace",
    "commit",
    &[a("workspace", Text)],
    &[
        MESSAGE,
        opt("attempt", Name),
        super::CONTROLLER,
        opt("flush_files", Text).from_stdin("--flush-files-stdin"),
    ],
    "commit after verified closure or supply all quiesced writers on stdin",
    run,
)
.form(&FORM)
.policy(Policy::Workspace("workspace"))
.saves();

fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let (home, events) = context.parts();
    let answer = WindowsCalls::new(home, args.get("controller")).commit(
        events,
        args.get_text("workspace").unwrap_or_default(),
        args.get_text("message"),
        args.get_text(crate::dispatch::CALLER),
        args.get_text("attempt"),
        args.get_text("flush_files"),
    )?;
    Ok(layerfs_home::disk::with_field(
        committed(&answer),
        "attempt",
        answer.get("attempt").cloned().unwrap_or_default(),
    ))
}
