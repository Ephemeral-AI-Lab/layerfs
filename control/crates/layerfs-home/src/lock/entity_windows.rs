//! Exclusive Windows entity locks. Sharing violations are reported on
//! the first open. No caller can infer an unlink right from a path.
use crate::disk::windows::{exclusive, Exclusive};
use crate::reply::outcome::{failed, refused, stopped};
use layerfs_protocol::sdk::SdkRefusal;
use std::{
    io,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

/// Upper bound accepted by the common lock API. Windows never waits on contention.
pub const WAIT: Duration = Duration::from_secs(120);

/// Held until the handle and the non-delete-sharing ancestor handles close.
#[derive(Debug)]
pub struct EntityLock {
    _held: Exclusive,
}

impl EntityLock {
    /// Identifying a previously opened file by path needs a Windows file ID.
    pub fn is_current(&self, _path: &Path) -> Result<bool, SdkRefusal> {
        Err(refused(
            "Unsupported",
            "Windows file identity is unavailable",
        ))
    }

    /// Release the lock without unlinking a path of unproven identity.
    pub fn remove(self, _path: &Path) -> Result<(), SdkRefusal> {
        Err(refused(
            "Unsupported",
            "NOT_CLEANED Windows entity lock retained",
        ))
    }
}

fn denied(error: io::Error, held: &str) -> SdkRefusal {
    if error.raw_os_error() == Some(32) {
        refused("Unavailable", held.to_owned())
    } else {
        failed(error)
    }
}

fn acquire(
    path: &Path,
    held: &str,
    stop: Option<&AtomicBool>,
    create: bool,
) -> Result<EntityLock, SdkRefusal> {
    if stop.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(stopped(None, false, None));
    }
    let lock = exclusive(path, create).map_err(|e| denied(e, held))?;
    Ok(EntityLock { _held: lock })
}

/// One exclusive open in an existing folder.
pub fn take(path: &Path, wait: Duration, held: &str) -> Result<EntityLock, SdkRefusal> {
    take_stoppable(path, wait, held, None)
}

/// Check cancellation before reaching the filesystem.
pub fn take_stoppable(
    path: &Path,
    _wait: Duration,
    held: &str,
    stop: Option<&AtomicBool>,
) -> Result<EntityLock, SdkRefusal> {
    acquire(path, held, stop, false)
}

/// Open the current name while pinning every containing folder.
pub fn take_current(path: &Path, wait: Duration, held: &str) -> Result<EntityLock, SdkRefusal> {
    take(path, wait, held)
}

/// Create missing folders under the caller's private root and lock once.
pub fn take_current_making(
    path: &Path,
    _wait: Duration,
    held: &str,
) -> Result<EntityLock, SdkRefusal> {
    acquire(path, held, None, true)
}

/// As for taking the current name, with cancellation checked before opening.
pub fn take_current_stoppable(
    path: &Path,
    wait: Duration,
    held: &str,
    stop: Option<&AtomicBool>,
) -> Result<EntityLock, SdkRefusal> {
    take_stoppable(path, wait, held, stop)
}
