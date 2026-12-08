//! Whether a host operation may go to its Sandbox's machine now: not while a
//! machine call holds the machine, nor, for a Sandbox a `machine start`
//! carried to its machine's new worker, before it runs there again.
use crate::record::SandboxRecord;
use crate::route::machine::Op;
use layerfs_protocol::sdk::SdkRefusal;
use std::path::Path;

/// Refuses `op` on Sandbox `record` while its machine is held, or while it
/// is carried (`waiting`).
pub(super) fn ready(home: &Path, record: &SandboxRecord, op: Op) -> Result<(), SdkRefusal> {
    let machine = record.machine();
    if let Some(found) = layerfs_machine::record::machine::MachineRecord::read(home, machine)? {
        found.not_held()?;
    }
    #[cfg(feature = "machine")]
    waiting(home, record, op)?;
    #[cfg(not(feature = "machine"))]
    let _ = op;
    Ok(())
}

/// Refuses `op` on Sandbox `record` while a `machine start` that replaced
/// its machine's worker of another build carried it to the new worker and
/// it does not run there yet (`layerfs_machine::carried`): `Unavailable`,
/// that start as the fix, which starts it again. Its start again (a create
/// with `revive`) and its remove go through.
#[cfg(feature = "machine")]
fn waiting(home: &Path, record: &SandboxRecord, op: Op) -> Result<(), SdkRefusal> {
    use layerfs_home::reply::outcome::{refused, with_fix};
    if matches!(op, Op::SandboxCreate | Op::SandboxClose) {
        return Ok(());
    }
    let machine = record.machine();
    let carried = layerfs_machine::carried(home, machine)?;
    if !carried.iter().any(|name| name == record.name()) {
        return Ok(());
    }
    let start = layerfs_machine::status::state::upgrade_worker(machine);
    let message = format!(
        "Sandbox {} was carried to machine {machine}'s new worker and has not started there \
         again yet; `{start}` starts it",
        record.name()
    );
    Err(with_fix(refused("Unavailable", message), start))
}
