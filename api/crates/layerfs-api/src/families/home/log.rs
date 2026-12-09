//! `home.log`: the calls made against this home, newest first.
use crate::dispatch::table::Kind::{Int, Name, Project, Text};
use crate::dispatch::table::{call, opt, Call};
use crate::dispatch::{Context, Form, Paging, Part};
use layerfs_home::log::calls::Filter;
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;

/// One logged call.
const ROW: Form = Form::of(
    &["call", "outcome", "logged_at", "caller"],
    &["project", "error"],
    &[
        "call",
        "outcome",
        "logged_at",
        "caller",
        "project",
        "error",
        "duration_ms",
        "client",
        "argv",
        "commit",
        "tag",
        "workspace",
        "workspace_id",
        "sandbox",
        "exit_code",
        "fast_forward",
    ],
);
const FORM: Form = Form::of(
    &["items"],
    &["next_cursor"],
    &["items", "next_cursor", "skipped"],
)
.parts(&[("items", Part::Rows(&ROW))]);

/// Its table entry: a read a UI polls, so it writes no log line.
pub(crate) const CALL: Call = call(
    "home",
    "log",
    &[],
    &[
        opt("call", Text),
        opt("project", Project),
        opt("client", Name),
        opt("tag", Text),
        opt("outcome", Text),
        opt("by", Text),
        opt("workspace", Text),
        opt("since", Int),
        opt("limit", Int),
        opt("cursor", Text).redact(),
    ],
    "the calls made against this home, newest first",
    run,
)
.quiet()
.form(&FORM)
.paged(Paging::Cursor);

/// Runs `home.log`.
fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let text = |name: &str| args.get_text(name).map(str::to_owned);
    let filter = Filter {
        call: text("call"),
        project: text("project"),
        client: text("client"),
        tag: text("tag"),
        outcome: text("outcome"),
        by: match args.get_text("by") {
            Some(by) => Some(layerfs_home::log::calls::checked_by(by)?),
            None => None,
        },
        workspace: text("workspace"),
        since: args.get_int("since"),
    };
    layerfs_home::log::calls::page(
        &context.home,
        &filter,
        args.get_text("cursor"),
        args.get_int("limit"),
    )
}
