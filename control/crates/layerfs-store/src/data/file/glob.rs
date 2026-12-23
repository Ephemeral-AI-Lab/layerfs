//! `file.glob`: one page of the paths a pattern matches.
use super::list::positional;
use super::read::{items, pin, run, take, text, Page};
use super::requests::FileSearch;
use crate::admin::route::methods::Args;
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;
use std::path::Path;

/// The filters a search was given.
pub(super) fn search_filters(request: &FileSearch, grep: bool) -> Vec<(&'static str, SdkValue)> {
    let mut given = vec![
        ("branch", SdkValue::text(&request.branch)),
        ("pattern", SdkValue::text(&request.pattern)),
        (
            "path",
            if grep {
                text(&request.path)
            } else {
                SdkValue::text(request.path.as_deref().unwrap_or("/"))
            },
        ),
        ("exclude", text(&request.exclude)),
        ("given_at", text(&request.at)),
    ];
    if grep {
        // a flag left off is no filter: the cursor's holds
        let fold = request.ignore_case.then_some(SdkValue::Bool(true));
        given.push(("include", text(&request.include)));
        given.push(("ignore_case", fold.unwrap_or_default()));
        given.extend([
            (
                "paths",
                if request.paths.is_empty() {
                    SdkValue::Null
                } else {
                    SdkValue::List(request.paths.iter().map(SdkValue::text).collect())
                },
            ),
            (
                "fixed",
                request
                    .fixed
                    .then_some(SdkValue::Bool(true))
                    .unwrap_or_default(),
            ),
            (
                "before",
                request.before.map_or(SdkValue::Null, SdkValue::Int),
            ),
            ("after", request.after.map_or(SdkValue::Null, SdkValue::Int)),
            (
                "files_only",
                request
                    .files_only
                    .then_some(SdkValue::Bool(true))
                    .unwrap_or_default(),
            ),
            (
                "count",
                request
                    .count
                    .then_some(SdkValue::Bool(true))
                    .unwrap_or_default(),
            ),
        ]);
    }
    given
}

/// The engine arguments of a search page.
pub(super) fn search_args(page: &Page) -> Args {
    let mut args = Args::default();
    args.at(
        &page.text("branch").unwrap_or_default(),
        page.pin().as_deref(),
    )
    .opt("path", page.text("path").as_deref())
    .text("pattern", &page.text("pattern").unwrap_or_default())
    .opt("exclude", page.text("exclude").as_deref())
    .opt("include", page.text("include").as_deref());
    let fold = (page.filters.iter())
        .any(|(name, value)| *name == "ignore_case" && *value == SdkValue::Bool(true));
    args.boolean("ignoreCase", fold.then_some(true));
    match page.place() {
        SdkValue::Text(after_path) => {
            args.int("pageSize", Some(page.limit))
                .text("afterPath", &after_path);
        }
        SdkValue::Map(_) => {
            let place = page.place();
            args.int("pageSize", Some(page.limit))
                .opt("afterPath", place.get_text("path"))
                .opt("afterRoot", place.get_text("root"))
                .int("afterSkip", place.get_int("skip"))
                .int("afterSkipped", place.get_int("skipped"))
                .int("afterOffset", place.get_int("offset"))
                .int("afterLine", place.get_int("line"))
                .int("afterFollowing", place.get_int("following"))
                .opt("afterProof", place.get_text("proof"))
                .boolean("afterDone", place.get_bool("done").then_some(true));
        }
        _ => positional(page, &mut args),
    }
    args
}

/// `file.glob`: one page of the paths under a folder that match one of its
/// globs, each `{ path, type, inode }` as a folder listing's entry.
pub fn glob(home: &Path, events: &mut Events<'_>, request: &FileSearch) -> Outcome {
    glob_with_detail(home, events, request, true)
}

/// Only the long answer needs a count of all hidden matches. The projection
/// belongs to this call, so a cursor can be resumed in either form.
pub fn glob_with_detail(
    home: &Path,
    events: &mut Events<'_>,
    request: &FileSearch,
    detail: bool,
) -> Outcome {
    let mut given = search_filters(request, false);
    // a filter left off is no filter: the cursor's holds
    let more = (!request.patterns.is_empty())
        .then(|| SdkValue::List(request.patterns.iter().map(SdkValue::text).collect()));
    given.push(("patterns", more.unwrap_or_default()));
    let page = Page::of("file.glob", given, request.cursor.as_deref(), request.limit)?;
    let mut args = search_args(&page);
    if !detail {
        args.put("omitHiddenCount", SdkValue::Bool(true));
    }
    if let Some((_, patterns)) = (page.filters.iter()).find(|(name, _)| *name == "patterns") {
        if *patterns != SdkValue::Null {
            args.put("patterns", patterns.clone());
        }
    }
    let value = run(home, events, &request.project, "file.glob", args)?;
    let row = |row: &SdkValue| {
        SdkValue::map([
            ("path", take(row, "path")),
            ("type", take(row, "type")),
            ("inode", take(row, "inode")),
        ])
    };
    let next_place = match take(&value, "nextAfterPath") {
        SdkValue::Null => take(&value, "nextPagePos"),
        after => after,
    };
    Ok(SdkValue::map([
        ("items", items(&value, row)),
        ("next_cursor", page.next(next_place, pin(&value))),
        ("commit", pin(&value)),
        ("root", take(&value, "root")),
        ("path", take(&value, "path")),
        ("skipped_hidden", take(&value, "removed_count")),
    ]))
}
