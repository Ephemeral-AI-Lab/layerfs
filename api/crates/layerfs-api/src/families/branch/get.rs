//! `branch.get`: one Branch and its head Commit.
use crate::dispatch::guard::scope::Rule;
use crate::dispatch::table::Kind::{Name, Project};
use crate::dispatch::table::{a, call, Call};
use crate::dispatch::{Context, Form};
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::data::branch::{get, BranchGet};

/// The head to pass as `--expected`; `forked_from` is the Commit the
/// Branch was forked at.
const FORM: Form = Form::of(
    &["commit"],
    &[],
    &["commit", "forked_from", "branch", "id", "base", "root"],
);

/// Its table entry.
pub(crate) const CALL: Call = call(
    "branch",
    "get",
    &[a("project", Project), a("branch", Name)],
    &[],
    "one Branch and its head Commit",
    run,
)
.scoped(Rule::BranchGet)
.form(&FORM)
.read_only();

/// Runs `branch.get`.
fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let text = |name: &str| args.get_text(name).map(str::to_owned);
    let request = BranchGet {
        project: text("project").unwrap_or_default(),
        branch: text("branch").unwrap_or_default(),
    };
    let (home, events) = context.parts();
    get(home, events, &request)
}
