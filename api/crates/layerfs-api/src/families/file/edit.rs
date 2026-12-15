//! `file.edit`: replace a text in a file; one Commit.
use super::write::{EXPECTED, UNCHANGED_SINCE};
use super::{guard, text};
use crate::dispatch::guard::scope::Rule;
use crate::dispatch::table::Kind::{Bool, Name, Project, Text};
use crate::dispatch::table::{a, call, opt, Call, MESSAGE};
use crate::dispatch::{Context, Form, Policy};
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::data::file::{edit, FileEdit};

/// A write's answer and how many occurrences were `replaced`: always in the
/// long form (1 for a plain edit), in the short form only past 1.
const FORM: Form = Form::of(
    &["commit"],
    &[
        "unchanged",
        "replaced",
        "changed_lines",
        "changed_lines_omitted",
        "merged",
        "overwritten",
        "overwritten_count",
    ],
    &[
        "commit",
        "unchanged",
        "replaced",
        "changed_lines",
        "changed_lines_omitted",
        "merged",
        "overwritten",
        "overwritten_count",
        "outcome",
        "branch",
        "parent",
        "root",
        "message",
        "created_at",
    ],
)
.short_when(&[("replaced", more_than_one)]);

/// Whether more than one occurrence was replaced.
fn more_than_one(fields: &[(String, SdkValue)], _asked: &[&str]) -> bool {
    (fields.iter())
        .any(|(key, value)| key == "replaced" && matches!(value, SdkValue::Int(n) if *n > 1))
}

/// Its table entry.
pub(crate) const CALL: Call = call(
    "file",
    "edit",
    &[
        a("project", Project),
        a("branch", Name),
        a("path", Text).redact_path(),
    ],
    &[
        opt("old_string", Text).redact().required().repeat(),
        opt("new_string", Text).redact().required().repeat(),
        opt("replace_all", Bool),
        EXPECTED,
        UNCHANGED_SINCE,
        MESSAGE,
    ],
    "apply one or more replacement pairs in order; one Commit",
    run,
)
.scoped(Rule::File(&["path"]))
.policy(Policy::Project("project"))
.saves()
.form(&FORM)
.agent();

/// Runs `file.edit`; the table requires `--old-string` and `--new-string`.
fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let side = |name: &str| match args.get(name) {
        Some(SdkValue::Text(text)) => vec![text.clone()],
        Some(SdkValue::List(list)) => list
            .iter()
            .filter_map(|item| match item {
                SdkValue::Text(text) => Some(text.clone()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    let (old, new) = (side("old_string"), side("new_string"));
    if old.is_empty() || old.len() != new.len() {
        return Err(refused(
            "InvalidInput",
            "give equally many --old-string and --new-string values",
        ));
    }
    let request = FileEdit {
        project: text(args, "project").unwrap_or_default(),
        branch: text(args, "branch").unwrap_or_default(),
        path: text(args, "path").unwrap_or_default(),
        edits: old.into_iter().zip(new).collect(),
        replace_all: args.get_bool("replace_all"),
        guard: guard(args),
    };
    let (home, events) = context.parts();
    edit(home, events, &request)
}
