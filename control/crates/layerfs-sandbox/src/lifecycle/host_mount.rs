//! A host mount on its way, as a `machine stop` of the host machine sees
//! it. The mount is admitted under the home lock, under which a stop also
//! records the machine `stopped`: it is refused, or it holds
//! `machine/<host>/mount.lock` shared before that stop reads what holds the
//! machine. It keeps the lock until its daemon is recorded, and a stop
//! looks for the lock before it looks for daemons, so one of the two looks
//! sees the mount, whatever its Store's kind and in whichever process it
//! runs. The system drops the lock of a process that ends.
use layerfs_home::disk::{paths, private_dir};
use layerfs_home::lock::flock;
use layerfs_home::names::HOST_MACHINE;
use layerfs_home::reply::outcome::{failed, refused};
use layerfs_machine::record::machine::MachineRecord;
use layerfs_protocol::sdk::SdkRefusal;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// A host mount that has not ended; its drop lets a stop pass.
pub struct HostMount(File);

impl Drop for HostMount {
    fn drop(&mut self) {
        // a child forked meanwhile shares the lock until its exec
        flock::unlock(&self.0);
    }
}

/// The lock file, made when it is missing if `create`: this user's alone,
/// since whoever can open it can hold it, and open to read and write, which
/// a shared and an exclusive lock need on NFS.
fn open(home: &Path, create: bool) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(paths::host_mount_lock(home))
}

/// Admits a host mount and holds the host machine for it. The caller holds
/// the home lock; a stopped host machine is `Unavailable`.
pub fn begin(home: &Path) -> Result<HostMount, SdkRefusal> {
    MachineRecord::admit_host(home, HOST_MACHINE)?;
    private_dir(&paths::machine_dir(home, HOST_MACHINE))?;
    let file = open(home, true).map_err(failed)?;
    match flock::try_lock(&file, false).map_err(failed)? {
        true => Ok(HostMount(file)),
        // a stop looks only once the machine is recorded stopped
        false => Err(refused("Busy", "a machine stop is reading the host mounts")),
    }
}

/// Whether a host mount of any process is on its way: one non-blocking try,
/// released at once.
pub(crate) fn on_its_way(home: &Path) -> Result<bool, SdkRefusal> {
    let file = match open(home, false) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        opened => opened.map_err(failed)?,
    };
    let free = flock::try_lock(&file, true).map_err(failed)?;
    if free {
        flock::unlock(&file);
    }
    Ok(!free)
}
