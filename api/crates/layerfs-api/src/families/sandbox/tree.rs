//! `sandbox.tree <sandbox> [--full]` (layerfs-project#227 §2.1, §3.1): the
//! Sandbox as the home's records describe it, then its daemons, each
//! carrying `more: true` when it has Workspaces; with `--full`, each
//! daemon's Workspaces too, read once from the machine's worker for a
//! Sandbox on a worker machine (a worker that is busy or silent leaves
//! `workspaces_not_listed: true`). A list longer than 20 shows its first 20
//! and `<list>_count`. It reads records only.
//! Its answer is the node `home get --with tree` shows for it (`SANDBOX_NODE`).
use crate::dispatch::table::Kind::{Bool, Name};
use crate::dispatch::table::{a, call, opt, Call};
use crate::dispatch::Context;
use crate::families::home::get::SANDBOX_NODE;
use layerfs_home::reply::outcome::Outcome;
use layerfs_inspect::node::kind::{Id, Kind};
use layerfs_protocol::sdk::SdkValue;

/// Its table entry: it reads records and never opens the home.
pub(crate) const CALL: Call = call(
    "sandbox",
    "tree",
    &[a("sandbox", Name)],
    &[opt("full", Bool)],
    "a Sandbox and its daemons, from the records; with --full, their Workspaces too",
    run,
)
.unopened()
.form(&SANDBOX_NODE)
.read_only();

fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let sandbox = args.get_text("sandbox").unwrap_or("");
    let full = args.get("full") == Some(&SdkValue::Bool(true));
    layerfs_inspect::tree::build::tree(&context.home, &Id::new(Kind::Sandbox, sandbox), full)
}
