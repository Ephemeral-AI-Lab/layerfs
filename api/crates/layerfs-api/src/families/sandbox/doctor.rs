//! `sandbox.doctor`: one Sandbox (its runtime and network), then each of
//! its daemons; with `--full`, each daemon's Workspaces too
//! (layerfs-project#227 D3). On a worker machine the Sandbox's subtree is
//! probed inside the worker by one request. Under a machine or worker that
//! is not usable, nothing is tried.
use crate::dispatch::table::Kind::{Bool, Name};
use crate::dispatch::table::{a, call, opt, phase, Call, PROGRESS};
use crate::dispatch::Context;
use crate::doctor::{self, SANDBOX};
use layerfs_home::reply::outcome::Outcome;
use layerfs_inspect::node::kind::{Id, Kind};
use layerfs_protocol::sdk::SdkValue;

/// Its table entry.
pub(crate) const CALL: Call = call(
    "sandbox",
    "doctor",
    &[a("sandbox", Name)],
    &[opt("full", Bool), PROGRESS],
    "check one Sandbox, then each of its daemons; with --full, their Workspaces too",
    run,
)
.reads()
.unopened()
.form(&SANDBOX)
.phases(&[phase("self"), phase("daemons"), phase("workspaces")]);

fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let sandbox = args.get_text("sandbox").unwrap_or("");
    let id = Id::new(Kind::Sandbox, sandbox);
    doctor::run(context, id, doctor::options(args))
}
