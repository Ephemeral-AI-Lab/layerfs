//! `commit.list`: a Branch's Commits, newest first.
use crate::dispatch::guard::scope::Rule;
use crate::dispatch::table::Kind::{Int, Name, Project, Text};
use crate::dispatch::table::{a, call, opt, Call};
use crate::dispatch::{Context, Form, Paging, Part};
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::data::commit::{list, CommitList};

/// One Commit; on main, one publication with the Branch it came from.
const ROW: Form = Form::of(
    &["commit"],
    &["message", "message_truncated", "caller", "source_branch"],
    &[
        "commit",
        "message",
        "message_truncated",
        "caller",
        "source_branch",
        "branch",
        "parent",
        "second_parent",
        "base",
        "root",
        "via",
        "created_at",
        "merged_from",
        "source_commit",
        "size",
        "new_canonical_bytes",
        "new_stored_bytes",
        "new_metadata_bytes",
    ],
);
/// `forked_from`, on a Branch's last page: the node the Branch was forked
/// at. The list holds only the Branch's own Commits, so a fresh fork lists
/// none and its head is this node.
const FORM: Form = Form::of(
    &["items"],
    &["next_cursor", "forked_from"],
    &["items", "next_cursor", "forked_from"],
)
.parts(&[("items", Part::Rows(&ROW))]);

/// Its table entry.
pub(crate) const CALL: Call = call(
    "commit",
    "list",
    &[a("project", Project), a("branch", Name)],
    &[
        opt("at", Name).commit_id(),
        opt("limit", Int),
        opt("cursor", Text).redact(),
    ],
    "a Branch's Commits, newest first",
    run,
)
.reads()
.scoped(Rule::History)
.form(&FORM)
.paged(Paging::Cursor)
.agent();

/// Runs `commit.list`.
fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let text = |name: &str| args.get_text(name).map(str::to_owned);
    let request = CommitList {
        project: text("project").unwrap_or_default(),
        branch: text("branch").unwrap_or_default(),
        at: text("at"),
        limit: args.get_int("limit"),
        cursor: text("cursor"),
    };
    let (home, events) = context.parts();
    list(home, events, &request)
}
