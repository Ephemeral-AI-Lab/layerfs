//! `file.read`: read a text file, or a window of its lines.
use super::text;
use crate::dispatch::guard::scope::Rule;
use crate::dispatch::table::Kind::{Int, Name, Project, Text};
use crate::dispatch::table::{a, call, opt, Call};
use crate::dispatch::{Context, Form, Paging};
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::data::file::{read, FileRead};

/// `text` for a text file (an empty one `""`), `binary` for one that is
/// not text; `size`, the whole file's bytes, always, so a window that is
/// not the whole text shows it; `next_line` while lines are left.
const FORM: Form = Form::of(
    &["text", "size"],
    &[
        "start_line",
        "commit",
        "next_line",
        "next_offset",
        "next_offset_proof",
        "line_truncated",
        "binary",
    ],
    &[
        "text",
        "next_line",
        "next_offset",
        "next_offset_proof",
        "line_truncated",
        "binary",
        "size",
        "commit",
        "root",
        "path",
        "start_line",
        "end_line",
    ],
)
.short_when(&[("commit", paged)]);

fn paged(fields: &[(String, SdkValue)], _asked: &[&str]) -> bool {
    fields
        .iter()
        .any(|(key, value)| key == "next_line" && matches!(value, SdkValue::Int(_)))
}

/// Its table entry.
pub(crate) const CALL: Call = call(
    "file",
    "read",
    &[
        a("project", Project),
        a("branch", Name),
        a("path", Text).redact_path(),
    ],
    &[
        opt("at", Name).commit_id(),
        opt("line", Int),
        opt("limit", Int),
        opt("offset", Int),
        opt("offset_proof", Text),
    ],
    "read a text file, or a window of its lines",
    run,
)
.reads()
.scoped(Rule::File(&["path"]))
.form(&FORM)
.paged(Paging::Line)
.agent();

/// Runs `file.read`.
fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let request = FileRead {
        project: text(args, "project").unwrap_or_default(),
        branch: text(args, "branch").unwrap_or_default(),
        at: text(args, "at"),
        path: text(args, "path").unwrap_or_default(),
        line: args.get_int("line"),
        limit: args.get_int("limit"),
        offset: args.get_int("offset"),
        offset_proof: text(args, "offset_proof"),
    };
    let (home, events) = context.parts();
    read(home, events, &request)
}
