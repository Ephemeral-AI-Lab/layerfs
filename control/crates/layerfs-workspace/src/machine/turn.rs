//! A mount's turn on its Sandbox's folder: a start's wait before the folder
//! is taken, and the reach question a mount behind a slow start asks itself.
use layerfs_protocol::sdk::SdkRefusal;
use layerfs_sandbox::route::machine::Host;

/// A daemon's start on a server that answers is usually over by then.
const START: std::time::Duration = std::time::Duration::from_millis(500);

/// A mount's turn on its Sandbox's folder. One that waits longer than a
/// start takes, and finds no daemon of its Store recorded (or a record this
/// build cannot read, which provides no started-daemon evidence), may be behind mounts that each
/// wait for a server that does not answer: it asks that server itself, beside
/// them, before it waits on, so all are refused after one wait and with the
/// cause.
pub(super) fn turn(
    host: &Host,
    directory: &std::path::Path,
) -> Result<layerfs_store::data::project::record::discovery::Guard, SdkRefusal> {
    use layerfs_sandbox::record::discovery::{guard, guard_soon};
    if let Some(guard) = guard_soon(directory, START)? {
        return Ok(guard);
    }
    if !layerfs_sandbox::record::discovery::daemon_recorded(directory, &host.store) {
        layerfs_sandbox::route::machine::send::reaches(host)?;
    }
    guard(directory)
}
