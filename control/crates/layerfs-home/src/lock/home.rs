//! The home lock, `layerfs.lock` (H §7.8): it guards record writes and
//! Sandbox-name uniqueness. Only host processes take it. Taking it waits,
//! bounded: a readiness wait, never a `Busy` refusal. Within one process,
//! calls take turns before the file lock, since `flock` is held per open
//! file description. A thread that holds it takes it again at once, so a
//! record writer can take it whether or not its caller already holds it,
//! however either spells the home: takes meet by the lock file's device
//! and inode, so a relative path, a `..` or a symlink reach the one entry
//! (#1397). The file lock stays held until the last guard drops, in any
//! order.
use crate::reply::outcome::{failed, refused, stopped};
use layerfs_protocol::sdk::SdkRefusal;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

/// How long a call waits for another holder of the home lock.
pub const WAIT: Duration = Duration::from_secs(120);
const PAUSE: Duration = Duration::from_millis(5);

/// A home's `layerfs.lock` as the filesystem knows it: the same for every
/// spelling of the home.
#[derive(Clone, Copy, PartialEq, Eq)]
struct LockId {
    dev: u64,
    ino: u64,
}

struct HeldHome {
    id: LockId,
    /// The home as the first take spelled it.
    path: PathBuf,
    thread: ThreadId,
    depth: usize,
    /// Empty while the first acquisition is waiting for the file lock.
    file: Option<File>,
}

static HELD: Mutex<Vec<HeldHome>> = Mutex::new(Vec::new());
static FREED: Condvar = Condvar::new();

/// The held home lock; dropping it releases it.
pub struct HomeLock {
    id: LockId,
}

impl Drop for HomeLock {
    fn drop(&mut self) {
        release(self.id);
    }
}

/// One take of the home whose lock file is `id` by this thread is over;
/// the last frees it.
fn release(id: LockId) {
    let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(at) = held.iter().position(|entry| entry.id == id) {
        held[at].depth -= 1;
        if held[at].depth == 0 {
            let entry = held.swap_remove(at);
            if let Some(file) = entry.file {
                crate::lock::flock::unlock(&file);
            }
            FREED.notify_all();
        }
    }
}

/// Takes the lock of `home`, waiting up to [`WAIT`] for its holder.
pub fn take(home: &Path) -> Result<HomeLock, SdkRefusal> {
    take_stoppable(home, None)
}

/// Like [`take`], stopping at once with `Stopped` if `stop` is requested while waiting.
pub fn take_stoppable(home: &Path, stop: Option<&AtomicBool>) -> Result<HomeLock, SdkRefusal> {
    let is_stopped = || stop.is_some_and(|flag| flag.load(Ordering::Acquire));
    if is_stopped() {
        return Err(stopped(None, false, None));
    }
    let deadline = Instant::now() + WAIT;
    let me = std::thread::current().id();
    if let Some(lock) = again(home, me) {
        return Ok(lock);
    }
    let file = open(home)?;
    let id = identify(&file)?;
    {
        let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match held.iter_mut().find(|entry| entry.id == id) {
                None => break,
                // Another spelling of a home this thread holds: closing
                // `file` leaves the `flock` on the held description.
                Some(entry) if entry.thread == me => {
                    entry.depth += 1;
                    return Ok(HomeLock { id });
                }
                Some(_) => {}
            }
            if is_stopped() {
                return Err(stopped(None, false, None));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(expired(home));
            }
            let slice = if stop.is_some() {
                left.min(PAUSE)
            } else {
                left
            };
            held = FREED
                .wait_timeout(held, slice)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        held.push(HeldHome {
            id,
            path: home.to_owned(),
            thread: me,
            depth: 1,
            file: None,
        });
    }
    loop {
        if is_stopped() {
            release(id);
            return Err(stopped(None, false, None));
        }
        match crate::lock::flock::try_lock(&file, true) {
            Ok(true) => {
                let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
                let entry = held
                    .iter_mut()
                    .find(|entry| entry.id == id)
                    .expect("home lock acquisition reserved this entry");
                entry.file = Some(file);
                return Ok(HomeLock { id });
            }
            Ok(false) if Instant::now() < deadline => std::thread::sleep(PAUSE),
            Ok(false) => {
                release(id);
                return Err(expired(home));
            }
            Err(error) => {
                release(id);
                return Err(failed(error));
            }
        }
    }
}

/// Takes `home` again when this thread holds it under the same spelling,
/// with no file opened.
fn again(home: &Path, me: ThreadId) -> Option<HomeLock> {
    let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    let entry = held
        .iter_mut()
        .find(|entry| entry.thread == me && entry.path == home)?;
    entry.depth += 1;
    Some(HomeLock { id: entry.id })
}

/// `home`'s `layerfs.lock`, made with the home folder when missing.
fn open(home: &Path) -> Result<File, SdkRefusal> {
    crate::record::file::private_dir(home)?;
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(home.join("layerfs.lock"))
        .map_err(failed)
}

/// The device and inode of an open lock file.
fn identify(file: &File) -> Result<LockId, SdkRefusal> {
    let meta = file.metadata().map_err(failed)?;
    Ok(LockId {
        dev: meta.dev(),
        ino: meta.ino(),
    })
}

fn expired(home: &Path) -> SdkRefusal {
    refused(
        "Unavailable",
        format!(
            "another process held {} for {} s; nothing was changed",
            home.join("layerfs.lock").display(),
            WAIT.as_secs()
        ),
    )
}
