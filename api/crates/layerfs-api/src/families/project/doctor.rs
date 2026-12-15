//! `project.doctor`: one project's record, its place in its Store's own
//! list and its manifest (layerfs-project#227 §2.3). A project has nothing
//! under it, so it takes no `--full`; the data audit that `--full` read is
//! `project verify` (D7), and `--full` is refused as an unknown option,
//! with no alias.
use crate::dispatch::table::Kind::Project;
use crate::dispatch::table::{a, call, phase, Call, PROGRESS};
use crate::dispatch::Context;
use crate::doctor::{self, PROJECT};
use layerfs_home::reply::outcome::Outcome;
use layerfs_inspect::doctor::probe::Options;
use layerfs_inspect::node::kind::{Id, Kind};
use layerfs_protocol::sdk::SdkValue;

/// Its table entry.
pub(crate) const CALL: Call = call(
    "project",
    "doctor",
    &[a("project", Project)],
    &[PROGRESS],
    "check one project: its record, its Store's list and its manifest",
    run,
)
.reads()
.unopened()
.form(&PROJECT)
.phases(&[phase("self")]);

fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let project = args.get_text("project").unwrap_or("");
    let id = Id::new(Kind::Project, project);
    doctor::run(context, id, Options::default())
}
