//! Reversible plain detach, then bounded connection and request finish.
use super::state::{Drained, KernelSession, PendingCleanup};
use crate::{mount, MountWork};
use fuser::SessionPhase;
use nix::errno::Errno;
use std::{fs, os::unix::fs::MetadataExt, sync::atomic::Ordering, time::Instant};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Detach {
    /// The kernel acknowledged the detach; kernel admission is now terminal.
    Detached,
    /// The kernel's reversible answer. Nothing changed: requests were and
    /// remain serviced normally and no terminal error was injected.
    Busy,
}

impl KernelSession {
    /// One plain detach attempt while ordinary request service continues.
    /// `EBUSY` leaves everything unchanged; any other errno is returned as-is.
    pub fn detach(&mut self) -> Result<Detach, Errno> {
        if self.is_detached() || self.forced_attempted || self.aborted.get().is_some() {
            return Err(Errno::EINVAL);
        }
        if self.is_ours_mounted().map_err(|_| Errno::ESTALE)? {
            let result = mount::detach(self.mounting, &self.directory);
            if result == Err(Errno::EBUSY) {
                return Ok(Detach::Busy);
            }
            if self.is_ours_mounted().map_err(|_| Errno::ESTALE)? {
                return Err(result.err().unwrap_or(Errno::EIO));
            }
        }
        self.detached.store(true, Ordering::Release);
        let _ = self.queue.stop_receive();
        Ok(Detach::Detached)
    }

    /// Bounded finish after a verified plain detach, with one abort+stop
    /// fallback for copied mount namespaces and [`Drained::pending`] handoff.
    pub fn drain_detached(mut self) -> Box<Drained> {
        self.invalidator = None;
        if self.removed.is_none() {
            self.removed = Some(self.remove_directory());
        }
        let mut quiesced = self.quiesce_until(Instant::now() + self.drain_wait);
        if quiesced.is_none() {
            self.abort_and_stop();
            quiesced = self.quiesce_until(Instant::now() + self.drain_wait);
        }
        self.finish_drained(quiesced)
    }

    /// Waits up to `deadline` for active requests to reach zero and every
    /// receive loop to reach `SessionPhase::Joined`.
    pub(super) fn quiesce_until(&self, deadline: Instant) -> Option<MountWork> {
        match self.queue.wait_quiescent(deadline) {
            Ok(work) if work.active == 0 => {}
            _ => return None,
        }
        if let (Some(monitor), true) = (&self.monitor, self.owner.is_some()) {
            let mut loops = monitor.snapshot();
            while loops.phase != SessionPhase::Joined {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return None;
                }
                loops = monitor.wait_for_change(loops.revision, remaining);
            }
        }
        match self.queue.wait_quiescent(deadline) {
            Ok(work) if work.active == 0 => Some(work),
            _ => None,
        }
    }

    /// Completes a detached session synchronously when `quiesced` is `Some`,
    /// or hands remaining join/lane handles to [`PendingCleanup`] when a
    /// worker stayed blocked past `drain_wait`.
    pub(super) fn finish_drained(mut self, quiesced: Option<MountWork>) -> Box<Drained> {
        let removed = self
            .removed
            .take()
            .unwrap_or_else(|| self.remove_directory());
        let forced = self.forced();
        let failed_demands = self.fence.failed_demands();
        if let Some(work) = quiesced {
            if let Some(owner) = self.owner.take() {
                if let Ok(outcome) = owner.join() {
                    self.outcome = Some(outcome);
                }
            }
            if let Some(watcher) = self.watcher.take() {
                let _ = watcher.join();
            }
            let _ = self.queue.finish();
            return Box::new(Drained {
                mount: self.mount,
                directory: self.directory,
                outcome: self.outcome,
                work,
                opcodes: self.accounting.observe(),
                removed,
                forced,
                failed_demands,
                pending: None,
            });
        }
        let work = self.queue.work().unwrap_or_default();
        let opcodes = self.accounting.observe();
        let pending = PendingCleanup {
            owner: self.owner.take(),
            watcher: self.watcher.take(),
            queue: self.queue,
            directory: self.directory.clone(),
        };
        Box::new(Drained {
            mount: self.mount,
            directory: self.directory,
            outcome: None,
            work,
            opcodes,
            removed,
            forced,
            failed_demands,
            pending: Some(pending),
        })
    }

    /// The one removal of a directory this session created; an adopted one
    /// is kept.
    pub(super) fn remove_directory(&self) -> std::io::Result<()> {
        let Some(directory) = &self.owned_directory else {
            return Ok(());
        };
        remove_owned(directory, &self.directory)
    }
}

fn remove_owned(directory: &fs::File, path: &std::path::Path) -> std::io::Result<()> {
    let original = directory.metadata()?;
    let current = fs::symlink_metadata(path)?;
    if (original.dev(), original.ino()) != (current.dev(), current.ino()) {
        return Err(std::io::Error::from_raw_os_error(Errno::ESTALE as i32));
    }
    fs::remove_dir(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detached_session_leaves_a_replacement_directory_alone() {
        let path = std::env::temp_dir().join(format!("layerfs-dir-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        let original = fs::File::open(&path).unwrap();
        fs::remove_dir(&path).unwrap();
        fs::create_dir(&path).unwrap();
        let error = remove_owned(&original, &path).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(Errno::ESTALE as i32));
        fs::remove_dir(&path).unwrap();
    }
}
