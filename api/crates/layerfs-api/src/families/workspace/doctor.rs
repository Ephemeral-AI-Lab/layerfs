//! `workspace.doctor <sandbox>:<w>` (Ephemeral-AI-Lab/layerfs#829): one
//! Workspace's own checks, as `sandbox doctor --full` gives its node: its
//! daemon lists it, its root answers, and it holds no uncertain outcome or
//! retained custody (`workspace.activity`, Ephemeral-AI-Lab/layerfs#747).
//! When its daemon, Sandbox or machine is not usable it is `not_checked`
//! with `blocked_by`. A Workspace has nothing under it: no `--full`.
use crate::dispatch::table::Kind::Text;
use crate::dispatch::table::{a, call, phase, Call, PROGRESS};
use crate::dispatch::Context;
use crate::doctor::{self, WORKSPACE};
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_inspect::doctor::probe::Options;
use layerfs_inspect::node::kind::{Id, Kind};
use layerfs_protocol::sdk::SdkValue;

/// Its table entry.
pub(crate) const CALL: Call = call(
    "workspace",
    "doctor",
    &[a("workspace", Text)],
    &[PROGRESS],
    "check one Workspace: its daemon lists it, its root answers and no outcome is uncertain",
    run,
)
.reads()
.unopened()
.form(&WORKSPACE)
.phases(&[phase("self")]);

fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let workspace = args.get_text("workspace").unwrap_or("");
    let id = Id::new(Kind::Workspace, workspace);
    if !id.valid() {
        return Err(refused(
            "InvalidInput",
            format!("workspace.doctor: a Workspace is written <sandbox>:<name>, not `{workspace}`"),
        ));
    }
    doctor::run(context, id, Options::default())
}
