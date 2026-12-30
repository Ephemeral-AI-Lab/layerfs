//! Per-entity locks (#536 §8): `machine/<m>/start.lock`, `store/<s>/lock`
//! and `sandbox/<name>/lock`, each an exclusive `flock` on a 0600 file in
//! the entity's folder. The order is home, then start, then store, then
//! sandbox, never the reverse. None is held across a worker call, a VM boot
//! or a byte transfer, except the start lock across the start it guards:
//! the `op` intent keeps other operations out meanwhile. A wait for a
//! holder is bounded and is a readiness wait, not a retry.
use crate::reply::outcome::{failed, refused, stopped};
use layerfs_protocol::sdk::SdkRefusal;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// How long a Store or Sandbox lock waits for its holder.
pub const WAIT: Duration = Duration::from_secs(120);
const PAUSE: Duration = Duration::from_millis(5);

/// A held entity lock; dropping it releases it.
#[derive(Debug)]
pub struct EntityLock(File);

impl Drop for EntityLock {
    fn drop(&mut self) {
        crate::lock::flock::unlock(&self.0);
    }
}

impl EntityLock {
    /// Whether `path` still links the file this lock holds: a holder that
    /// removed it, or its folder, has moved later takers to a new file.
    pub fn is_current(&self, path: &Path) -> Result<bool, SdkRefusal> {
        same_inode(&self.0, path)
    }

    /// Store a fixed-size fingerprint under a held step lock. An interrupted
    /// update must leave either the old proof, the new proof or no usable proof.
    pub fn remember(&self, fingerprint: &[u8; 32]) -> Result<(), SdkRefusal> {
        use std::os::unix::fs::{FileExt, MetadataExt};
        let meta = self.0.metadata().map_err(failed)?;
        if !meta.is_file() || meta.nlink() != 1 {
            return Err(refused("Conflict", "unexpected links to a step lock"));
        }
        self.0.set_len(0).map_err(failed)?;
        self.0.write_all_at(fingerprint, 0).map_err(failed)
    }

    /// Record the expected result before a rename or unlink. A short
    /// append leaves the first proof intact and cannot authorize deletion.
    pub fn prepare_change(&self, next: &[u8; 32]) -> Result<(), SdkRefusal> {
        use std::os::unix::fs::FileExt;
        if self.remembered()?.is_none() {
            return Err(refused("Conflict", "missing original step proof"));
        }
        self.0.set_len(32).map_err(failed)?;
        self.0.write_all_at(next, 32).map_err(failed)
    }

    /// Keep the second slot until the final fingerprint is complete.
    pub fn finish_change(&self, proof: &[u8; 32]) -> Result<(), SdkRefusal> {
        use std::os::unix::fs::FileExt;
        self.0.write_all_at(proof, 0).map_err(failed)?;
        self.0.set_len(32).map_err(failed)
    }

    /// Only a complete fingerprint on this lock is evidence of ownership.
    pub fn pending_change(&self) -> Result<Option<[u8; 32]>, SdkRefusal> {
        self.slot(32)
    }

    /// The primary fingerprint, unchanged while a transition is prepared.
    pub fn remembered(&self) -> Result<Option<[u8; 32]>, SdkRefusal> {
        self.slot(0)
    }

    fn slot(&self, offset: u64) -> Result<Option<[u8; 32]>, SdkRefusal> {
        use std::os::unix::fs::{FileExt, MetadataExt};
        let meta = self.0.metadata().map_err(failed)?;
        if meta.nlink() != 1 || !(offset + 32..=64).contains(&meta.len()) {
            return Ok(None);
        }
        let mut value = [0; 32];
        self.0.read_exact_at(&mut value, offset).map_err(failed)?;
        Ok(Some(value))
    }

    /// Removes `path` while this lock is held, then releases it.
    pub fn remove(self, path: &Path) -> Result<(), SdkRefusal> {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(failed(error)),
        }
    }
}

/// One attempt on a permanent lock file shared by users of a resource.
pub fn try_current(path: &Path, exclusive: bool) -> Result<Option<EntityLock>, SdkRefusal> {
    try_opened(open_lock(path)?, path, exclusive)
}

/// Probe a removable lock. Recreate a missing lock only when its
/// associated record still exists, as it may on older layouts.
pub fn try_current_for(
    path: &Path,
    exclusive: bool,
    record: &Path,
) -> Result<Option<EntityLock>, SdkRefusal> {
    match open_file(path, false) {
        Ok(file) => try_opened(file, path, exclusive),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if record.try_exists().map_err(failed)? {
                try_current(path, exclusive)
            } else {
                Ok(None)
            }
        }
        Err(error) => Err(failed(error)),
    }
}

fn try_opened(file: File, path: &Path, exclusive: bool) -> Result<Option<EntityLock>, SdkRefusal> {
    if !crate::lock::flock::try_lock(&file, exclusive).map_err(failed)? {
        return Ok(None);
    }
    let lock = EntityLock(file);
    Ok(lock.is_current(path)?.then_some(lock))
}

fn open_lock(path: &Path) -> Result<File, SdkRefusal> {
    open_file(path, true).map_err(failed)
}

fn open_file(path: &Path, create: bool) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

fn unavailable(wait: Duration, held: &str) -> SdkRefusal {
    refused(
        "Unavailable",
        format!("{held} for {} s; nothing was changed", wait.as_secs()),
    )
}

fn lock_until(
    file: &File,
    wait: Duration,
    deadline: Instant,
    held: &str,
    stop: Option<&AtomicBool>,
) -> Result<(), SdkRefusal> {
    loop {
        if stop.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err(stopped(None, false, None));
        }
        if crate::lock::flock::try_lock(file, true).map_err(failed)? {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(unavailable(wait, held));
        }
        std::thread::sleep(PAUSE);
    }
}

fn same_inode(file: &File, path: &Path) -> Result<bool, SdkRefusal> {
    use std::os::unix::fs::MetadataExt;
    let opened = file.metadata().map_err(failed)?;
    let linked = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(failed(error)),
    };
    Ok(opened.dev() == linked.dev() && opened.ino() == linked.ino())
}

/// Takes the lock file `path` (its folder must exist), waiting up to
/// `wait`; past it the call is refused `Unavailable` with `held`, and
/// nothing was changed.
pub fn take(path: &Path, wait: Duration, held: &str) -> Result<EntityLock, SdkRefusal> {
    take_stoppable(path, wait, held, None)
}

/// Like [`take`], stopping at once with `Stopped` if `stop` is requested while waiting.
pub fn take_stoppable(
    path: &Path,
    wait: Duration,
    held: &str,
    stop: Option<&AtomicBool>,
) -> Result<EntityLock, SdkRefusal> {
    let file = open_lock(path)?;
    lock_until(&file, wait, Instant::now() + wait, held, stop)?;
    Ok(EntityLock(file))
}

/// Takes `path` like [`take`], verifying after locking that `path` still
/// points to the locked inode so [`EntityLock::remove`] cannot race with waiters.
pub fn take_current(path: &Path, wait: Duration, held: &str) -> Result<EntityLock, SdkRefusal> {
    take_current_stoppable(path, wait, held, None)
}

/// Like [`take_current`], for a lock whose folder a holder may remove
/// with it (a machine create that failed before it recorded the machine):
/// the folder is made (0700) before each open, so a taker that finds it
/// gone, or wakes holding the removed file, makes it again and takes the
/// new file, all within `wait`. A readiness wait, not a retry.
pub fn take_current_making(
    path: &Path,
    wait: Duration,
    held: &str,
) -> Result<EntityLock, SdkRefusal> {
    let dir = path
        .parent()
        .ok_or_else(|| refused("Failed", "a lock file needs a folder"))?;
    let deadline = Instant::now() + wait;
    loop {
        crate::record::file::private_dir(dir)?;
        let file = match open_file(path, true) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if Instant::now() >= deadline {
                    return Err(unavailable(wait, held));
                }
                std::thread::sleep(PAUSE);
                continue;
            }
            Err(error) => return Err(failed(error)),
        };
        lock_until(&file, wait, deadline, held, None)?;
        if same_inode(&file, path)? {
            return Ok(EntityLock(file));
        }
        crate::lock::flock::unlock(&file);
        if Instant::now() >= deadline {
            return Err(unavailable(wait, held));
        }
    }
}

/// Like [`take_current`], stopping at once with `Stopped` if `stop` is requested while waiting.
pub fn take_current_stoppable(
    path: &Path,
    wait: Duration,
    held: &str,
    stop: Option<&AtomicBool>,
) -> Result<EntityLock, SdkRefusal> {
    let deadline = Instant::now() + wait;
    for attempt in 0usize.. {
        let file = open_lock(path)?;
        lock_until(&file, wait, deadline, held, stop)?;
        if same_inode(&file, path)? {
            return Ok(EntityLock(file));
        }
        crate::lock::flock::unlock(&file);
        if attempt > 0 && Instant::now() >= deadline {
            return Err(unavailable(wait, held));
        }
    }
    unreachable!()
}
