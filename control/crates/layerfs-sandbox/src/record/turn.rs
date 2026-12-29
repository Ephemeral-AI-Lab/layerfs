//! A Sandbox's whole-operation discovery turn. Its permanent lock lives
//! beside the Sandbox folder, so removing that folder cannot unlink the lock
//! inode while another call waits on it.
use layerfs_protocol::sdk::SdkRefusal;
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

/// The permanent discovery lock beside Sandbox folder `directory`:
/// `sandbox/.<name>.lock`.
pub fn turn_path(directory: &Path) -> PathBuf {
    let mut name = OsString::from(".");
    name.push(directory.file_name().unwrap_or_default());
    name.push(".lock");
    directory.with_file_name(name)
}

/// Takes the Sandbox folder's whole-operation discovery turn.
pub fn guard(
    directory: &Path,
) -> Result<layerfs_store::data::project::record::discovery::Guard, SdkRefusal> {
    if let Some(parent) = directory.parent() {
        layerfs_home::disk::private_dir(parent)?;
    }
    layerfs_store::data::project::record::discovery::guard_at(directory, &turn_path(directory))
}

/// [`guard`], returning `None` when its turn does not come within `wait`.
pub fn guard_soon(
    directory: &Path,
    wait: std::time::Duration,
) -> Result<Option<layerfs_store::data::project::record::discovery::Guard>, SdkRefusal> {
    if let Some(parent) = directory.parent() {
        layerfs_home::disk::private_dir(parent)?;
    }
    layerfs_store::data::project::record::discovery::guard_soon_at(
        directory,
        &turn_path(directory),
        wait,
    )
}
