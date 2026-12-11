//! `machine.doctor`: one machine (its provider, daemon, bundle and disk),
//! then its worker, each Sandbox on it and each PostgreSQL Store it
//! reaches; with `--full`, every level below (layerfs-project#227 D3).
//! What depends on a machine or worker that is `error` or `not_checked` is
//! not tried: it is `not_checked` with `blocked_by`.
use crate::dispatch::table::Kind::{Bool, Name};
use crate::dispatch::table::{a, call, opt, phase, Call, PROGRESS};
use crate::dispatch::Context;
use crate::doctor::{self, MACHINE};
use layerfs_home::reply::outcome::Outcome;
use layerfs_inspect::node::kind::{Id, Kind};
use layerfs_protocol::sdk::SdkValue;

/// Its table entry.
pub(crate) const CALL: Call = call(
    "machine",
    "doctor",
    &[a("machine", Name)],
    &[opt("full", Bool), PROGRESS],
    "check a machine, then its worker, Sandboxes and Store reaches; with --full, every level below",
    run,
)
.reads()
.unopened()
.form(&MACHINE)
.phases(&[
    phase("self"),
    phase("workers"),
    phase("sandboxes"),
    phase("store_reaches"),
]);

fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let machine = args.get_text("machine").unwrap_or("");
    let id = Id::new(Kind::Machine, machine);
    doctor::run(context, id, doctor::options(args))
}
