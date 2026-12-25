//! `workspace.changes`: every uncommitted change of a Workspace, one page
//! at a time, where `workspace.status` lists those of one bounded read.
use crate::dispatch::guard::scope::Rule;
use crate::dispatch::guard::scope::IN_PROJECT;
use crate::dispatch::table::Kind::{Int, Text};
use crate::dispatch::table::{a, call, opt, Call};
use crate::dispatch::{Context, Form, Paging, Part};
use layerfs_home::reply::cursor::{limit, make, resume, DEFAULT_LIMIT};
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;
use layerfs_workspace::route::send::{status, StatusRequest};

/// The call a cursor belongs to.
const NAME: &str = "workspace.changes";
/// One change; a file is the usual `type`.
const ROW: Form = Form::of(&["path", "change"], &["type"], &["path", "change", "type"])
    .usual(&[("type", "file")]);
const FORM: Form = Form::of(
    &["items"],
    &["next_cursor", "partial"],
    &["items", "next_cursor", "partial"],
)
.parts(&[("items", Part::Rows(&ROW))]);

/// Its table entry.
pub(crate) const CALL: Call = call(
    "workspace",
    "changes",
    &[a("workspace", Text)],
    &[
        opt("path", Text).redact_path(),
        opt("limit", Int),
        opt("cursor", Text).redact(),
    ],
    "every uncommitted change of a Workspace, one page at a time",
    run,
)
.reads()
.form(&FORM)
.paged(Paging::Cursor)
.scoped(Rule::Workspace);

/// Runs `workspace.changes`: one page of at most `limit` overlay rows, read
/// in the overlay's order (not path order), from where `cursor` left off.
/// A page can hold fewer changes than rows while `next_cursor` still leads
/// on. Under `path` the daemon reads on past pages that hold nothing, up to
/// 16 of them, so an empty page with a cursor is rare (#1146); a page is
/// never larger than one control record (#1145). `partial` says a row's
/// path was not found or a Commit holds changes the page cannot list.
fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let ws = args.get_text("workspace").unwrap_or("").to_owned();
    let rows = limit(NAME, args.get_int("limit"), DEFAULT_LIMIT)?;
    let given = [
        ("workspace", SdkValue::text(&ws)),
        (
            "path",
            SdkValue::opt_text(args.get_text("path").map(str::to_owned)),
        ),
    ];
    let carried = match args.get_text("cursor") {
        Some(text) => Some(resume(NAME, text, &given)?),
        None => None,
    };
    let path = (args.get_text("path"))
        .or_else(|| carried.as_ref().and_then(|carried| carried.text("path")))
        .map(str::to_owned);
    let after = (carried.as_ref())
        .and_then(|carried| match carried.place() {
            SdkValue::Text(place) => Some(place.as_str()),
            _ => None,
        })
        .map(str::to_owned);
    let request = StatusRequest {
        ws: ws.clone(),
        path: path.clone(),
        after,
        limit: Some(rows),
        scope: args.get_text(IN_PROJECT).map(str::to_owned),
    };
    let (home, events) = context.parts();
    let answer = status(home, events, &request)?;
    let items = match answer.get("changes") {
        Some(SdkValue::List(items)) => items.clone(),
        _ => Vec::new(),
    };
    let fields = [
        ("workspace", SdkValue::text(&ws)),
        ("path", SdkValue::opt_text(path)),
    ];
    let next = (answer.get_text("next")).map(|place| make(NAME, SdkValue::text(place), &fields));
    Ok(SdkValue::map([
        ("items", SdkValue::List(items)),
        ("next_cursor", SdkValue::opt_text(next)),
        ("partial", SdkValue::Bool(answer.get_bool("partial"))),
    ]))
}
