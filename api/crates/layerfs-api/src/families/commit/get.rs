//! `commit.get`: one Commit by id, prefix or attempt.
use crate::dispatch::guard::scope::Rule;
use crate::dispatch::table::Kind::{Name, Project};
use crate::dispatch::table::{a, call, opt, Call};
use crate::dispatch::{Context, Form};
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::data::commit::{get, CommitGet};

/// `branch` is the Branch the Commit was made on; a publication of main
/// answers its `source_branch` and `source_commit`, and the `message` of
/// that Commit. `root` is the Commit's tree, in the short form too.
const FORM: Form = Form::of(
    &[],
    &["branch", "parent", "message", "caller", "root"],
    &[
        "branch",
        "parent",
        "message",
        "caller",
        "commit",
        "second_parent",
        "base",
        "root",
        "via",
        "created_at",
        "merged_from",
        "displaced",
        "overwritten",
        "overwritten_count",
        "units",
        "source_branch",
        "source_commit",
        "size",
        "new_canonical_bytes",
        "new_stored_bytes",
        "new_metadata_bytes",
    ],
);

/// Its table entry.
pub(crate) const CALL: Call = call(
    "commit",
    "get",
    &[a("project", Project), opt("commit", Name).commit_id()],
    &[opt("branch", Name), opt("attempt", Name)],
    "one Commit, by id, prefix of 8 or more characters, or attempt",
    run,
)
.reads()
.scoped(Rule::History)
.form(&FORM);

/// Runs `commit.get`.
fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let text = |name: &str| args.get_text(name).map(str::to_owned);
    let request = CommitGet {
        project: text("project").unwrap_or_default(),
        commit: text("commit"),
        attempt: text("attempt"),
        branch: text("branch"),
    };
    match (&request.commit, &request.attempt) {
        (Some(_), None) => {}
        (None, Some(key)) if layerfs_protocol::sdk::commit_attempt(key).is_some() => {}
        _ => {
            return Err(refused(
                "InvalidInput",
                "give a Commit id or prefix, or --attempt with 32 hex characters",
            ))
        }
    }
    let (home, events) = context.parts();
    get(home, events, &request)
}
