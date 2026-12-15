//! Whether a host operation may go to its Sandbox's machine now: not while a
//! machine call holds the machine.
use crate::record::SandboxRecord;
use crate::route::machine::Op;
use layerfs_protocol::sdk::SdkRefusal;
use std::path::Path;

/// Refuses `op` on Sandbox `record` while a machine call holds its machine.
pub(super) fn ready(home: &Path, record: &SandboxRecord, _op: Op) -> Result<(), SdkRefusal> {
    let machine = record.machine();
    if let Some(found) = layerfs_machine::record::machine::MachineRecord::read(home, machine)? {
        found.not_held()?;
    }
    Ok(())
}
