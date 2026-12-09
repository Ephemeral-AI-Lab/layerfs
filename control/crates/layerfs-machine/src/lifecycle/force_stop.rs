//! `machine stop --force`: for a worker that does not answer, an explicit
//! provider crash stop without a worker request, VM start or data
//! deletion; the Sandboxes on the machine are then closed by their records
//! without asking anything. Its phases are `check` and `stop`, as a plain
//! stop's; it answers what a stop does, with `forced`, `closed` and
//! `unknown_workspaces` (call surface 2.0). The stop and the close are the
//! Sandbox crate's ([`MachineUsers::force_stop`]); this file takes the
//! machine's lock and checks its record.
use crate::record::machine::MachineRecord;
use crate::{MachineUsers, Phases, STOP_PHASES};
use layerfs_home::names::MachineName;
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkRefusal;
use std::path::Path;
type Result<T> = std::result::Result<T, SdkRefusal>;

pub(crate) fn stop(
    home: &Path,
    events: &mut Events<'_>,
    name: &MachineName,
    users: &dyn MachineUsers,
) -> Outcome {
    let name = name.as_str();
    let mut phases = Phases::new(events, &STOP_PHASES);
    phases.begin("check");
    super::settle::touch_with(home, name, Some((phases.events(), "check")))?;
    force_record(home, name)?;
    let _start = crate::force_stop_lock(home, name)?;
    super::settle::touch_with(home, name, Some((phases.events(), "check")))?;
    users.force_stop(home, name, phases)
}

pub(crate) fn host_locked(
    home: &Path,
    events: &mut Events<'_>,
    name: &MachineName,
    users: &dyn MachineUsers,
) -> Outcome {
    let mut phases = Phases::new(events, &STOP_PHASES);
    phases.begin("check");
    users.force_stop(home, name.as_str(), phases)
}

/// Refuses only while a live process holds the machine (`Busy`), or a dead
/// `create`/`remove` remains unresolved; dead `start`/`stop` settles on write.
pub fn force_record(home: &Path, name: &str) -> Result<MachineRecord> {
    let record = MachineRecord::of(home, name)?;
    record.not_held()?;
    Ok(record)
}
