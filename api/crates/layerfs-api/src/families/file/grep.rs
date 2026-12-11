//! `file.grep`: search lines in several paths at one snapshot.
use super::text;
use crate::dispatch::guard::scope::Rule;
use crate::dispatch::table::Kind::{Bool, Int, Json, Name, Project, Text};
use crate::dispatch::table::{a, call, opt, Call};
use crate::dispatch::{Context, Form, Paging, Part};
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::data::file::{grep, FileGrep};

/// One matching line.
const ROW: Form = Form::of(
    &["path", "text"],
    &["line", "line_truncated", "context", "count"],
    &["path", "line", "text", "line_truncated", "context", "count"],
);
/// `skipped_binary` counts the files that are not text.
const FORM: Form = Form::of(
    &["items"],
    &["next_cursor"],
    &[
        "items",
        "next_cursor",
        "commit",
        "root",
        "path",
        "skipped_binary",
    ],
)
.parts(&[("items", Part::Rows(&ROW))]);

/// Its table entry.
pub(crate) const CALL: Call = call(
    "file",
    "grep",
    &[
        a("project", Project),
        a("branch", Name),
        a("pattern", Text).redact(),
        opt("path", Text).redact_path(),
    ],
    &[
        opt("include", Text).redact(),
        opt("exclude", Text).redact(),
        opt("ignore_case", Bool),
        opt("fixed", Bool),
        opt("after_context", Int),
        opt("before_context", Int),
        opt("context", Int),
        opt("files_only", Bool),
        opt("count", Bool),
        opt("paths", Json).redact(),
        opt("at", Name).commit_id(),
        opt("limit", Int),
        opt("cursor", Text).redact(),
    ],
    "search files and folders for lines matching a regular expression or literal text",
    run,
)
.reads()
.scoped(Rule::File(&["path", "paths"]))
.form(&FORM)
.paged(Paging::Cursor)
.agent();

/// Runs `file.grep`.
fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let paths = match args.get("paths") {
        None => Vec::new(),
        Some(SdkValue::List(paths)) => paths
            .iter()
            .map(|path| match path {
                SdkValue::Text(path) => Ok(path.clone()),
                _ => Err(refused(
                    "InvalidInput",
                    "paths must be a list of absolute paths",
                )),
            })
            .collect::<Result<Vec<_>, _>>()?,
        _ => {
            return Err(refused(
                "InvalidInput",
                "paths must be a list of absolute paths",
            ))
        }
    };
    let request = FileGrep {
        project: text(args, "project").unwrap_or_default(),
        branch: text(args, "branch").unwrap_or_default(),
        pattern: text(args, "pattern").unwrap_or_default(),
        patterns: Vec::new(),
        path: text(args, "path"),
        include: text(args, "include"),
        exclude: text(args, "exclude"),
        ignore_case: args.get_bool("ignore_case"),
        paths,
        fixed: args.get_bool("fixed"),
        before: args
            .get_int("before_context")
            .or_else(|| args.get_int("context")),
        after: args
            .get_int("after_context")
            .or_else(|| args.get_int("context")),
        files_only: args.get_bool("files_only"),
        count: args.get_bool("count"),
        at: text(args, "at"),
        limit: args.get_int("limit"),
        cursor: text(args, "cursor"),
    };
    let (home, events) = context.parts();
    grep(home, events, &request)
}
