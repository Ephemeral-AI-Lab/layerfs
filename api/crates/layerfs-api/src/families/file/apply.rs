//! `file.apply`: apply a list of changes; one Commit, all or none.
use super::write::{EXPECTED, UNCHANGED_SINCE};
use super::{guard, text};
use crate::dispatch::guard::scope::{Rule, UNIFIED_PATCH};
use crate::dispatch::table::Kind::{Json, Name, Project};
use crate::dispatch::table::{a, call, Call, MESSAGE};
use crate::dispatch::{Context, Form, Policy};
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store::data::file::{apply, FileApply};
use layerfs_store::data::Change;

const FORM: Form = Form::of(
    &["commit"],
    &[
        "unchanged",
        "merged",
        "overwritten",
        "overwritten_count",
        "changed_lines",
        "changed_lines_omitted",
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
        "changed_lines",
        "changed_lines_omitted",
    ],
);

/// Its table entry.
pub(crate) const CALL: Call = call(
    "file",
    "apply",
    &[a("project", Project), a("branch", Name), a("changes", Json)],
    &[EXPECTED, UNCHANGED_SINCE, MESSAGE],
    "apply a unified diff or a list of changes; one Commit, all or none",
    run,
)
.scoped(Rule::FileChanges)
.policy(Policy::Project("project"))
.saves()
.form(&FORM);

/// Runs `file.apply`.
fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let request = FileApply {
        project: text(args, "project").unwrap_or_default(),
        branch: text(args, "branch").unwrap_or_default(),
        changes: changes(args.get("changes"))?,
        unified_patch: args.get_text("changes").is_some() || args.get_bool(UNIFIED_PATCH),
        guard: guard(args),
    };
    let (home, events) = context.parts();
    apply(home, events, &request)
}

/// `file.apply`'s changes, each a record of the single calls' fields
/// (`op`, `path`, `from`, `to`, `content`, `old_string`, `new_string`,
/// `replace_all`, `mode`, `recursive`); the Store checks each name.
fn changes(value: Option<&SdkValue>) -> Result<Vec<Change>, SdkRefusal> {
    let normalized;
    let value = if let Some(SdkValue::Text(patch)) = value {
        normalized = layerfs_store_service::filesystem::change::patch::changes(patch)?;
        Some(&normalized)
    } else {
        value
    };
    let Some(SdkValue::List(list)) = value else {
        return Err(refused(
            "InvalidInput",
            "`changes` must be a list of changes or unified diff text",
        ));
    };
    let change = |change: &SdkValue| match change {
        SdkValue::Map(fields) => Ok(Change {
            fields: fields.clone(),
        }),
        _ => Err(refused("InvalidInput", "each change is a record")),
    };
    list.iter().map(change).collect()
}
