//! Exact per-connection custody: mount, receive loops, their owner and receipts.
use crate::{
    mount::{AbortWrite, MountEntry, Negotiation},
    request::{Accounting, OpcodeWork},
    DispatchError, MountRequests, MountWork,
};
use fuser::{SessionMonitor, SessionOutcome, SessionPhase, SessionSnapshot};
use layerfs_overlay::KernelMount;
use layerfs_vfs::ports::mount::{FailedDemands, Fence};
use nix::errno::Errno;
use std::{
    any::Any,
    fmt,
    fs::File,
    io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, OnceLock,
    },
    thread::JoinHandle,
    time::Duration,
};

/// Receive loops per connection: one per receive slot. A loop runs its
/// request itself, its owner job and Store reads included, so a request
/// waiting on a Store read holds its loop and a second loop lets another
/// request proceed meanwhile. Their owner jobs still take the one Workspace
/// lock in turn.
pub const RECEIVE_LOOPS: usize = crate::RECEIVE_SLOTS;

#[derive(Clone, Debug)]
pub struct SessionConfig {
    /// A new directory created by this attach; an existing path is refused.
    /// With `adopted`, an existing empty directory the caller checked, which
    /// this attach neither creates nor removes.
    pub directory: PathBuf,
    /// `directory` is an explicit mount point (host mode `--path`): it is
    /// mounted on as it is and kept at every detach and failure.
    pub adopted: bool,
    /// Who makes and removes the kernel mount.
    pub mounting: crate::mount::Mounting,
    /// Daemon identity recorded as the mount owner, never the command identity.
    pub owner_uid: u32,
    pub owner_gid: u32,
    /// Observation deadline for all-loop serving. Expiry cancels nothing.
    pub ready_wait: Duration,
    /// Observation deadline for loop joins and request drain.
    pub drain_wait: Duration,
    /// Control tree the connection's abort control is bound from; see
    /// [`crate::mount::control_root`].
    pub control: PathBuf,
    /// Negotiate the kernel writeback cache (`FUSE_WRITEBACK_CACHE`): the
    /// kernel then owns the file size and writes cached pages out later.
    /// A kernel that does not offer it fails the handshake with
    /// [`crate::mount::WRITEBACK_ABSENT`]; there is no fallback.
    pub writeback: bool,
    /// Use FUSE-over-io_uring instead of `/dev/fuse` reads. A kernel without
    /// it fails the handshake `Unsupported`; there is no fallback.
    pub io_uring: bool,
    /// [`crate::mount::Mounting::User`] only: mount with `allow_other`, so
    /// identities other than the owner's enter under kernel permission
    /// checks (#1207). A direct mount always has it; this is ignored there.
    pub allow_other: bool,
}

/// One mounted connection. Dropping it performs no detach, abort, join or
/// revocation: every terminal step is an explicit call with a retained result.
pub struct KernelSession {
    pub(super) mount: KernelMount,
    pub(super) directory: PathBuf,
    /// An adopted directory, which no path of this session removes.
    pub(super) adopted: bool,
    /// Who removes the kernel mount: every detach of this session uses it.
    pub(super) mounting: crate::mount::Mounting,
    /// The one removal attempt after a known detach, including its original error.
    pub(super) removed: Option<io::Result<()>>,
    pub(super) queue: MountRequests,
    /// The mount's fence, kept so its count outlives the request owner's release.
    pub(super) fence: Fence,
    pub(super) accounting: Arc<Accounting>,
    pub(super) negotiation: Option<Negotiation>,
    pub(super) entry: Option<MountEntry>,
    /// Taken by the one abort write; never reopened.
    pub(super) abort: Option<File>,
    /// That write's original result, readable by observers.
    pub(super) aborted: Arc<OnceLock<AbortWrite>>,
    /// The one plain detach of forced teardown.
    pub(super) forced_detach: DetachAttempt,
    pub(super) monitor: Option<SessionMonitor>,
    pub(super) owner: Option<JoinHandle<SessionOutcome>>,
    pub(super) watcher: Option<JoinHandle<()>>,
    pub(super) outcome: Option<SessionOutcome>,
    pub(super) detached: Arc<AtomicBool>,
    pub(super) drain_wait: Duration,
    /// Kernel cache invalidation for this connection, once it is serving.
    pub(super) invalidator: Option<super::Invalidator>,
    /// Refused write-out WRITEs of a writeback mount.
    pub(super) writeouts: super::Writeouts,
}
/// Maintained observations only: no syscall, SQL job or filesystem request.
#[derive(Clone, Copy, Debug)]
pub struct SessionFacts {
    pub mount: KernelMount,
    pub loops: Option<SessionSnapshot>,
    /// Every configured loop entered and none has exited.
    pub serving: bool,
    pub detached: bool,
    pub work: Result<MountWork, DispatchError>,
    pub opcodes: OpcodeWork,
    /// A connection-specific abort control was bound at attach.
    pub abort_bound: bool,
    /// The one abort write of forced teardown, once it was made.
    pub aborted: Option<AbortWrite>,
}
/// Forced teardown refused before any effect.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ForceRefusal {
    /// No abort control was bound to this connection at attach.
    AbortUnavailable,
    /// Already detached, or its one abort write was already made.
    NotServing,
}
/// The one plain detach attempt of forced teardown; none follows it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DetachAttempt {
    NotAttempted,
    Detached,
    /// The original errno. `EBUSY` here is aborted and still mounted, never
    /// the reversible answer of a normal probe.
    Failed(Errno),
}
/// The effects forced teardown had on this connection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Forced {
    pub abort: AbortWrite,
    pub detach: DetachAttempt,
    /// Admitted requests ended by one terminal reply; see `Fence`.
    pub terminal_replies: u64,
}
impl KernelSession {
    pub const fn mount(&self) -> KernelMount {
        self.mount
    }
    pub fn directory(&self) -> &Path {
        &self.directory
    }
    /// Recorded inside the completed handshake; absent only on a failed attach.
    pub fn negotiation(&self) -> Option<&Negotiation> {
        self.negotiation.as_ref()
    }
    pub fn entry(&self) -> Option<&MountEntry> {
        self.entry.as_ref()
    }
    /// Invalidation for this connection; absent before the handshake.
    pub fn invalidator(&self) -> Option<super::Invalidator> {
        self.invalidator.clone()
    }
    /// The serials whose write-out failed since the last call, in order.
    /// Always empty for a mount without writeback.
    pub fn take_writeout_failures(&self) -> Vec<u64> {
        self.writeouts.take()
    }
    /// Records a write-out failure the drain saw at its `fsync`.
    pub fn record_writeout_failure(&self, serial: u64) {
        self.writeouts.refused(serial);
    }
    /// The serials whose write-out failed since the last take, in order,
    /// left in the record.
    pub fn writeout_failures(&self) -> Vec<u64> {
        self.writeouts.pending()
    }
    /// A drain's `fsync` of `serial` succeeded: no refusal's mark on it
    /// stands any longer.
    pub fn writeout_flushed(&self, serial: u64) {
        self.writeouts.flushed(serial);
    }
    /// After a Commit read the record: marks `named`, the serials it refused
    /// over a failed `fsync`, and keeps only the marks of `running`, those
    /// whose write-outs can still be running.
    pub fn settle_writeouts(&self, running: &std::collections::BTreeSet<u64>, named: &[u64]) {
        self.writeouts.settle(running, named);
    }
    /// Those of `serials` that are marked.
    pub fn early_named_writeouts(&self, serials: &[u64]) -> Vec<u64> {
        self.writeouts.early(serials)
    }
    pub fn facts(&self) -> SessionFacts {
        self.observer().facts()
    }
    /// An observation handle for status while a terminal operation owns the
    /// session. It carries no detach, abort, join or release authority.
    pub fn observer(&self) -> SessionObserver {
        SessionObserver {
            mount: self.mount,
            queue: self.queue.clone(),
            accounting: self.accounting.clone(),
            monitor: self.monitor.clone(),
            detached: self.detached.clone(),
            abort_bound: self.abort.is_some() || self.aborted.get().is_some(),
            aborted: self.aborted.clone(),
        }
    }
    pub(super) fn is_detached(&self) -> bool {
        self.detached.load(Ordering::Acquire)
    }
    /// Present once the abort write was made, whatever it returned.
    pub(super) fn forced(&self) -> Option<Forced> {
        self.aborted.get().map(|abort| Forced {
            abort: *abort,
            detach: self.forced_detach,
            terminal_replies: self.fence.terminal_replies(),
        })
    }
}
/// Maintained observations of one connection, independent of who owns it.
#[derive(Clone)]
pub struct SessionObserver {
    mount: KernelMount,
    queue: MountRequests,
    accounting: Arc<Accounting>,
    monitor: Option<SessionMonitor>,
    detached: Arc<AtomicBool>,
    abort_bound: bool,
    aborted: Arc<OnceLock<AbortWrite>>,
}
impl SessionObserver {
    pub fn facts(&self) -> SessionFacts {
        let loops = self.monitor.as_ref().map(SessionMonitor::snapshot);
        let detached = self.detached.load(Ordering::Acquire);
        SessionFacts {
            mount: self.mount,
            loops,
            serving: !detached
                && loops.is_some_and(|loops| {
                    loops.phase == SessionPhase::Serving && loops.entered == loops.configured
                }),
            detached,
            work: self.queue.work(),
            opcodes: self.accounting.observe(),
            abort_bound: self.abort_bound,
            aborted: self.aborted.get().copied(),
        }
    }
}
impl fmt::Debug for SessionObserver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionObserver")
            .field("facts", &self.facts())
            .finish()
    }
}
impl fmt::Debug for KernelSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KernelSession")
            .field("mount", &self.mount)
            .field("directory", &self.directory)
            .field("removed", &self.removed)
            .field("facts", &self.facts())
            .field("owner_joined", &self.owner.is_none())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AttachPhase {
    Directory,
    Device,
    Filesystem,
    Mount,
    Handshake,
    Spawn,
    Serving,
    Receipt,
}
/// What remains of a failed attach after its one owned disposal attempt.
#[derive(Debug)]
pub enum AttachRemainder {
    /// No mount, loop, request owner or directory of this attempt remains.
    Disposed(Option<Box<Drained>>),
    /// A directory removal or request-owner release before any mount effect failed.
    Unmounted {
        directory: Option<io::Error>,
        lane: Option<DispatchError>,
    },
    /// Detach, join or request drain is not established; all handles are kept.
    Retained(Box<Undrained>),
    /// The `fusermount3` helper answered no device and a mount it may have
    /// made is not known gone (see the cause); no connection of this
    /// attempt exists to detach, and its directory is kept.
    Helper { lane: Option<DispatchError> },
}
/// Original failing boundary; a later attach is a new operation, never a replay.
#[derive(Debug)]
pub struct AttachFailure {
    pub phase: AttachPhase,
    pub cause: io::Error,
    /// True once the mount call returned success.
    pub mounted: bool,
    pub remainder: AttachRemainder,
}
impl fmt::Display for AttachFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "kernel attach {:?}: {}", self.phase, self.cause)
    }
}
impl std::error::Error for AttachFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DrainStage {
    /// Detach is not known; drain was refused before any wait.
    Detach,
    /// Not every created receive loop is known joined.
    Join,
    /// The session owner or admission watcher did not return normally.
    Owner,
    /// Received, running or retained request ownership remains.
    Requests,
    /// This mount's request owner refused its release.
    Lane,
}
/// The connection stays owned with its exact stopping stage; a later drain call
/// observes the same predicate again and replays no syscall.
pub struct Undrained {
    pub session: KernelSession,
    pub stage: DrainStage,
    pub loops: Option<SessionSnapshot>,
    pub work: Option<MountWork>,
    pub lane: Option<DispatchError>,
    /// Original panic payload of the owner or watcher thread.
    pub panic: Option<Box<dyn Any + Send>>,
    /// Present once forced teardown made its abort write.
    pub forced: Option<Forced>,
    /// The mount's failed base demands as recorded at the stop.
    pub failed_demands: FailedDemands,
}
impl fmt::Debug for Undrained {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Undrained")
            .field("stage", &self.stage)
            .field("loops", &self.loops)
            .field("work", &self.work)
            .field("lane", &self.lane)
            .field("panicked", &self.panic.is_some())
            .field("forced", &self.forced)
            .field("failed_demands", &self.failed_demands)
            .field("session", &self.session)
            .finish()
    }
}
/// Connection-drained receipt: detached, every created loop joined, no request
/// or receive unit left and the request owner released. It is necessary for terminal
/// unmount and never sufficient: engine, Store and control owners are separate.
#[derive(Debug)]
pub struct Drained {
    pub mount: KernelMount,
    pub directory: PathBuf,
    /// Original loop/cleanup outcomes; absent when no loop was ever created.
    pub outcome: Option<SessionOutcome>,
    pub work: MountWork,
    pub opcodes: OpcodeWork,
    /// The one removal attempt of the now unmounted directory; `Ok` with
    /// no attempt for an adopted directory, which is kept.
    pub removed: io::Result<()>,
    /// Present when forced teardown drained this connection.
    pub forced: Option<Forced>,
    /// Requests of this mount that ended on a failed base demand: the count
    /// with the first and the most recent original cause.
    pub failed_demands: FailedDemands,
}
impl Drained {
    /// Joined is disposal; clean additionally requires successful loops.
    pub fn clean(&self) -> bool {
        self.removed.is_ok() && self.outcome.as_ref().is_none_or(SessionOutcome::is_clean)
    }
}
