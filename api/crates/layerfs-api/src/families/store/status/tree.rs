//! `store.tree <store> [--full]` (layerfs-project#227 §2.1, §3.1): the
//! Store as the home's records describe it, then its projects. A project
//! has nothing under it, so `--full` shows the same nodes. A list longer
//! than 20 shows its first 20 and `projects_count`. It reads records only.
//! Its answer is the node `home get --with tree` shows for it (`STORE_NODE`).
use crate::dispatch::table::Kind::{Bool, Name};
use crate::dispatch::table::{a, call, opt, Call};
use crate::dispatch::Context;
use crate::families::home::get::STORE_NODE;
use layerfs_home::reply::outcome::Outcome;
use layerfs_inspect::node::kind::{Id, Kind};
use layerfs_protocol::sdk::SdkValue;

/// Its table entry: it reads records and never opens the home.
pub(crate) const CALL: Call = call(
    "store",
    "tree",
    &[a("store", Name)],
    &[opt("full", Bool)],
    "a Store and its projects, from the records",
    run,
)
.unopened()
.form(&STORE_NODE)
.read_only();

fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let store = args.get_text("store").unwrap_or("");
    let full = args.get("full") == Some(&SdkValue::Bool(true));
    layerfs_inspect::tree::build::tree(&context.home, &Id::new(Kind::Store, store), full)
}
