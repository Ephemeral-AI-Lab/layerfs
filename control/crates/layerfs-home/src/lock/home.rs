//! The home lock, `layerfs.lock` (H §7.8): it guards record writes and
//! Sandbox-name uniqueness. Only host processes take it. Taking it waits,
//! bounded: a readiness wait, never a `Busy` refusal. Within one process,
//! calls take turns before the file lock, since `flock` is held per open
//! file description. A thread that holds it takes it again at once, so a
//! record writer can take it whether or not its caller already holds it.
//! The file lock stays held until the last guard drops, in any order.
use crate::reply::outcome::{failed, refused, stopped};
use layerfs_protocol::sdk::SdkRefusal;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

/// How long a call waits for another holder of the home lock.
pub const WAIT: Duration = Duration::from_secs(120);
const PAUSE: Duration = Duration::from_millis(5);

struct HeldHome {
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
    home: PathBuf,
}

impl Drop for HomeLock {
    fn drop(&mut self) {
        release(&self.home);
    }
}

/// One take of `home` by this thread is over; the last frees it.
fn release(home: &Path) {
    let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(at) = held.iter().position(|entry| entry.path == home) {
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
    let home = home.to_owned();
    let me = std::thread::current().id();
    {
        let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match held.iter_mut().find(|entry| entry.path == home) {
                None => break,
                Some(entry) if entry.thread == me => {
                    entry.depth += 1;
                    return Ok(HomeLock { home });
                }
                Some(_) => {}
            }
            if is_stopped() {
                return Err(stopped(None, false, None));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(expired(&home));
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
            path: home.clone(),
            thread: me,
            depth: 1,
            file: None,
        });
    }
    let opened = crate::record::file::private_dir(&home).and_then(|()| {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(home.join("layerfs.lock"))
            .map_err(failed)
    });
    let file = match opened {
        Ok(file) => file,
        Err(refusal) => {
            release(&home);
            return Err(refusal);
        }
    };
    loop {
        if is_stopped() {
            release(&home);
            return Err(stopped(None, false, None));
        }
        match crate::lock::flock::try_lock(&file, true) {
            Ok(true) => {
                let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
                let entry = held
                    .iter_mut()
                    .find(|entry| entry.path == home)
                    .expect("home lock acquisition reserved this entry");
                entry.file = Some(file);
                return Ok(HomeLock { home });
            }
            Ok(false) if Instant::now() < deadline => std::thread::sleep(PAUSE),
            Ok(false) => {
                release(&home);
                return Err(expired(&home));
            }
            Err(error) => {
                release(&home);
                return Err(failed(error));
            }
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lock::flock::{try_lock, unlock};

    #[test]
    fn home_lock_survives_dropping_the_first_guard() {
        let nonce = crate::record::token::random().unwrap();
        let home = std::env::temp_dir().join(format!(
            "layerfs-home-lock-{}",
            layerfs_protocol::sdk::hex(&nonce[..8])
        ));
        let outer = take(&home).unwrap();
        let inner = take(&home).unwrap();
        let path = home.join("layerfs.lock");
        let contender = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();

        drop(outer);
        let acquired_early = try_lock(&contender, true).unwrap();
        if acquired_early {
            unlock(&contender);
        }
        drop(inner);
        let acquired_after_release = try_lock(&contender, true).unwrap();
        drop(contender);
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(home).unwrap();

        assert!(!acquired_early, "the second guard still owns the home lock");
        assert!(acquired_after_release, "the last guard releases the lock");
    }
}
