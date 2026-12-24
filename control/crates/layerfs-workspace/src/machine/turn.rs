//! A mount's turn on its Sandbox's folder: delegates to
//! [`layerfs_sandbox::route::place::folder_turn`].
use layerfs_protocol::sdk::SdkRefusal;
use layerfs_sandbox::route::machine::Host;

pub(super) fn turn(
    host: &Host,
    directory: &std::path::Path,
) -> Result<layerfs_store::data::project::record::discovery::Guard, SdkRefusal> {
    layerfs_sandbox::route::place::folder_turn(host, directory)
}
