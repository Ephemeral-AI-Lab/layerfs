//! Bounded connection and request finish after a verified forced detach.
use super::state::{Drained, KernelSession, PendingCleanup};
use crate::MountWork;
use fuser::SessionPhase;
use nix::errno::Errno;
use std::{fs, os::unix::fs::MetadataExt, time::Instant};

impl KernelSession {
    /// One finish after the verified forced detach: the abort and stop
    /// already ran, so one bounded wait decides.
    pub(super) fn drain_detached(mut self) -> Box<Drained> {
        self.invalidator = None;
        let removed = self.remove_directory();
        let quiesced = self.quiesce_until(Instant::now() + self.drain_wait);
        let forced = self.forced();
        let failed_demands = self.fence.failed_demands();
        let (work, outcome, pending) = if let Some(work) = quiesced {
            let outcome = self.owner.and_then(|owner| owner.join().ok());
            if let Some(watcher) = self.watcher {
                let _ = watcher.join();
            }
            let _ = self.queue.finish();
            (work, outcome, None)
        } else {
            let work = self.queue.work().unwrap_or_default();
            let pending = PendingCleanup {
                owner: self.owner,
                watcher: self.watcher,
                queue: self.queue,
                directory: self.directory.clone(),
            };
            (work, None, Some(pending))
        };
        Box::new(Drained {
            mount: self.mount,
            directory: self.directory,
            outcome,
            work,
            opcodes: self.accounting.observe(),
            removed,
            forced,
            failed_demands,
            pending,
        })
    }

    /// Waits up to `deadline` for active requests to reach zero and every
    /// receive loop to reach `SessionPhase::Joined`.
    fn quiesce_until(&self, deadline: Instant) -> Option<MountWork> {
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

    /// The one removal of a directory this session created; an adopted one
    /// is kept.
    fn remove_directory(&self) -> std::io::Result<()> {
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
