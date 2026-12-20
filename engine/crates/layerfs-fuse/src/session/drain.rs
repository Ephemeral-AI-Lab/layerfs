//! Reversible plain detach, then complete connection and request drain.
use super::state::{DrainStage, Drained, KernelSession, Undrained};
use crate::{mount, DispatchError, MountWork};
use fuser::SessionPhase;
use nix::errno::Errno;
use std::{any::Any, fs, sync::atomic::Ordering, time::Instant};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Detach {
    /// The kernel acknowledged the detach; kernel admission is now terminal.
    Detached,
    /// The kernel's reversible answer. Nothing changed: requests were and
    /// remain serviced normally and no terminal error was injected.
    Busy,
}
/// Where the shared join-and-quiesce half stopped, with what it observed.
pub(super) struct Stop {
    stage: DrainStage,
    panic: Option<Box<dyn Any + Send>>,
    lane: Option<DispatchError>,
}
impl KernelSession {
    /// One plain detach attempt while ordinary request service continues. Any
    /// other errno is the original unestablished outcome for the caller to keep.
    /// Refused before the syscall once forced teardown made its abort write:
    /// that path owns the connection's single detach.
    pub fn detach(&mut self) -> Result<Detach, Errno> {
        if self.is_detached() || self.aborted.get().is_some() {
            return Err(Errno::EINVAL);
        }
        match mount::detach(self.mounting, &self.directory) {
            Ok(()) => {
                self.detached.store(true, Ordering::Release);
                // Known detach is the fence: later receives are refused and
                // drain waiters wake. A running request keeps its disposition.
                let _ = self.queue.stop_receive();
                Ok(Detach::Detached)
            }
            Err(Errno::EBUSY) => Ok(Detach::Busy),
            Err(errno) => Err(errno),
        }
    }
    /// Establishes that every created loop is joined and no received, running
    /// or retained request remains, then releases the mount. Waits are bounded
    /// observations: expiry keeps the whole owner and fabricates nothing.
    pub fn drain(mut self) -> Result<Box<Drained>, Box<Undrained>> {
        if !self.is_detached() {
            return Err(self.undrained(DrainStage::Detach, None));
        }
        let deadline = Instant::now() + self.drain_wait;
        match self.quiesce(deadline) {
            Ok(work) => self.release(work),
            Err(stop) => Err(self.stopped(stop)),
        }
    }
    /// The half both terminal paths share: no request still running, every
    /// created loop joined, the owner and watcher returned, and no received or
    /// retained request left. A receive loop runs its request itself, so a
    /// running request is observed first: it is what keeps its loop unjoined.
    /// After a known detach and idle requests, remove the private directory
    /// before waiting for loops: rmdir also detaches copies in other mount
    /// namespaces, which can otherwise keep the kernel receive loops alive.
    pub(super) fn quiesce(&mut self, deadline: Instant) -> Result<MountWork, Stop> {
        let stop = |stage, panic| Stop {
            stage,
            panic,
            lane: None,
        };
        match self.queue.wait_quiescent(deadline) {
            Ok(work) if work.active == 0 => {}
            Ok(_) => return Err(stop(DrainStage::Requests, None)),
            Err(lane) => {
                return Err(Stop {
                    stage: DrainStage::Lane,
                    panic: None,
                    lane: Some(lane),
                })
            }
        }
        if self.is_detached() && self.removed.is_none() {
            self.removed = Some(self.remove_directory());
        }
        if let (Some(monitor), true) = (&self.monitor, self.owner.is_some()) {
            let mut loops = monitor.snapshot();
            while loops.phase != SessionPhase::Joined {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(stop(DrainStage::Join, None));
                }
                loops = monitor.wait_for_change(loops.revision, remaining);
            }
        }
        if let Some(owner) = self.owner.take() {
            match owner.join() {
                Ok(outcome) => self.outcome = Some(outcome),
                Err(payload) => return Err(stop(DrainStage::Owner, Some(payload))),
            }
        }
        if let Some(watcher) = self.watcher.take() {
            if let Err(payload) = watcher.join() {
                return Err(stop(DrainStage::Owner, Some(payload)));
            }
        }
        match self.queue.wait_quiescent(deadline) {
            Ok(work) if work.active == 0 && work.retained == 0 => Ok(work),
            Ok(_) => Err(stop(DrainStage::Requests, None)),
            Err(lane) => Err(Stop {
                stage: DrainStage::Lane,
                panic: None,
                lane: Some(lane),
            }),
        }
    }
    /// The release half, only for a detached and quiesced connection: the
    /// request owner and the original result of the one directory removal.
    /// Forced teardown that detached after quiescence removes it here.
    pub(super) fn release(mut self, work: MountWork) -> Result<Box<Drained>, Box<Undrained>> {
        if let Err(lane) = self.queue.finish() {
            let mut undrained = self.undrained(DrainStage::Lane, None);
            undrained.lane = Some(lane);
            return Err(undrained);
        }
        // No request remains: read passthrough's pins, backing ids and gap
        // fills end now, whoever still holds its state.
        self.passthrough.end();
        Ok(Box::new(Drained {
            mount: self.mount,
            forced: self.forced(),
            opcodes: self.accounting.observe(),
            removed: self
                .removed
                .take()
                .unwrap_or_else(|| self.remove_directory()),
            directory: self.directory,
            outcome: self.outcome,
            work,
            failed_demands: self.fence.failed_demands(),
        }))
    }
    /// The one removal of a directory this session created; an adopted one
    /// is kept.
    fn remove_directory(&self) -> std::io::Result<()> {
        if self.adopted {
            return Ok(());
        }
        fs::remove_dir(&self.directory)
    }
    pub(super) fn stopped(self, stop: Stop) -> Box<Undrained> {
        let mut undrained = self.undrained(stop.stage, stop.panic);
        if stop.lane.is_some() {
            undrained.lane = stop.lane;
        }
        undrained
    }
    pub(super) fn undrained(
        self,
        stage: DrainStage,
        panic: Option<Box<dyn Any + Send>>,
    ) -> Box<Undrained> {
        let facts = self.facts();
        Box::new(Undrained {
            stage,
            loops: facts.loops,
            work: facts.work.ok(),
            lane: facts.work.err(),
            panic,
            forced: self.forced(),
            failed_demands: self.fence.failed_demands(),
            session: self,
        })
    }
}
