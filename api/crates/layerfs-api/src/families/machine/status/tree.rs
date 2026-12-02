//! `machine.tree <machine> [--full]` (layerfs-project#227 §2.1, §3.1): the
//! machine as the home's records describe it, then its worker, Sandboxes
//! and Store reaches, each described, a child with children of its own
//! carrying `more: true`; with `--full`, every level below, a worker
//! machine's Workspaces read once from its worker. A list longer than 20
//! shows its first 20 and `<list>_count`. It reads records only: no probe,
//! no `--live`.
//! Its answer is the node `home get --with tree` shows for it (`MACHINE_NODE`).
use crate::dispatch::table::Kind::{Bool, Name};
use crate::dispatch::table::{a, call, opt, Call};
use crate::dispatch::Context;
use crate::families::home::get::MACHINE_NODE;
use layerfs_home::reply::outcome::Outcome;
use layerfs_inspect::node::kind::{Id, Kind};
use layerfs_protocol::sdk::SdkValue;

/// Its table entry: it reads records and never opens the home.
pub(crate) const CALL: Call = call(
    "machine",
    "tree",
    &[a("machine", Name)],
    &[opt("full", Bool)],
    "a machine and what is on it, from the records; with --full, every level below",
    run,
)
.unopened()
.form(&MACHINE_NODE)
.read_only();

fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let machine = args.get_text("machine").unwrap_or("");
    let full = args.get("full") == Some(&SdkValue::Bool(true));
    layerfs_inspect::tree::build::tree(&context.home, &Id::new(Kind::Machine, machine), full)
}
