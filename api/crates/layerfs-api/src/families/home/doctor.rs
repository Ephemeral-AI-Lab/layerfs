//! `home.doctor`: the home (its layout, its records, free space), then each
//! machine, Store and bucket, each with its own default check; with
//! `--full`, every level below (layerfs-project#227 D3). It changes
//! nothing, not even a home that does not exist yet.
use crate::dispatch::table::Kind::Bool;
use crate::dispatch::table::{call, opt, phase, Call, PROGRESS};
use crate::dispatch::Context;
use crate::doctor::{self, HOME};
use layerfs_home::reply::outcome::Outcome;
use layerfs_inspect::node::kind::Id;
use layerfs_protocol::sdk::SdkValue;

/// Its table entry: it never opens (creates or converts) the home.
pub(crate) const CALL: Call = call(
    "home",
    "doctor",
    &[],
    &[opt("full", Bool), PROGRESS],
    "check the home, then each machine, Store and bucket; with --full, every level below",
    run,
)
.reads()
.unopened()
.form(&HOME)
.phases(&[
    phase("self"),
    phase("machines"),
    phase("stores"),
    phase("buckets"),
]);

fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    doctor::run(context, Id::home(), doctor::options(args))
}
