//! Commit after the controller has accounted for writers.
use crate::dispatch::table::Kind::Text;
use crate::dispatch::table::{a, call, Call, MESSAGE};
use crate::dispatch::{Context, Form, Policy};
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;
use layerfs_workspace::answers::committed;
use layerfs_workspace::route::send::commit;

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

pub(super) const CALL: Call = call(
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

fn run(_: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let answer = commit(
        args.get_text("controller").unwrap_or_default(),
        args.get_text("workspace").unwrap_or_default(),
        args.get_text("message"),
        args.get_text(crate::dispatch::CALLER),
    )?;
    Ok(committed(&answer))
}
