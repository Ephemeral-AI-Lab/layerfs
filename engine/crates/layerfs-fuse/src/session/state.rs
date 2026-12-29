//! Exact per-connection custody: mount, receive loops, their owner and receipts.
use crate::{
    mount::{AbortWrite, MountEntry, Mounting, Negotiation},
    request::{Accounting, OpcodeWork},
    DispatchError, MountRequests, MountWork,
};
use fuser::{SessionMonitor, SessionOutcome, SessionPhase, SessionSnapshot};
use layerfs_overlay::KernelMount;
use layerfs_vfs::ports::mount::{FailedDemands, Fence};
use nix::errno::Errno;
use std::{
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
    pub mounting: Mounting,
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
    /// Pin the original private directory across detach to prevent inode reuse.
    /// Adopted paths have no pin and are never removed.
    pub(super) owned_directory: Option<File>,
    /// Who removes the kernel mount: every detach of this session uses it.
    pub(super) mounting: Mounting,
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
    /// True once forced abort/stop has been attempted on this connection.
    pub(super) forced_attempted: bool,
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
/// The effects forced teardown had on this connection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Forced {
    /// Result of the one abort write, or `None` when no `fusectl` control was bound.
    pub abort: Option<AbortWrite>,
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
    pub const fn mounting(&self) -> Mounting {
        self.mounting
    }
    /// True only for this connection. A different mount or a failed scan is
    /// never evidence that the original path can be detached or removed.
    pub fn is_ours_mounted(&self) -> io::Result<bool> {
        match crate::mount::mounted_at(&self.directory)? {
            None => Ok(false),
            Some(current)
                if self
                    .entry
                    .as_ref()
                    .is_some_and(|bound| super::forced::same_mount(bound, &current)) =>
            {
                Ok(true)
            }
            Some(_) => Err(io::Error::from_raw_os_error(Errno::ESTALE as i32)),
        }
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
    /// Present once forced abort/stop was attempted on this connection.
    pub(super) fn forced(&self) -> Option<Forced> {
        self.forced_attempted.then(|| Forced {
            abort: self.aborted.get().copied(),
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
    /// Why the mount stopped ([`MountRequests::stopped_by`]).
    pub fn stopped_by(&self) -> Option<String> {
        self.queue.stopped_by()
    }
    pub fn facts(&self) -> SessionFacts {
        let loops = self.monitor.as_ref().map(SessionMonitor::snapshot);
        let detached = self.detached.load(Ordering::Acquire);
        SessionFacts {
            mount: self.mount,
            loops,
            serving: !detached
                && loops.is_some_and(|loops| {
                    loops.phase == SessionPhase::Serving && loops.entered == RECEIVE_LOOPS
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
    /// Lazy detach left this product's mount in `/proc/self/mountinfo`.
    StillMounted(Box<StillMounted>),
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

/// Returned when forced teardown attempted abort and lazy detach, yet
/// `/proc/self/mountinfo` still lists this product's mount at `directory`.
pub struct StillMounted {
    pub session: KernelSession,
    pub mounting: Mounting,
    pub directory: PathBuf,
    pub detach_error: Option<Errno>,
    pub forced: Option<Forced>,
}
impl StillMounted {
    /// Manual shell command for an operator to clear the stubborn mount.
    pub fn manual_hint(&self) -> String {
        match self.mounting {
            Mounting::Direct => format!("umount -l {}", self.directory.display()),
            Mounting::User => format!("fusermount3 -uz {}", self.directory.display()),
        }
    }
}
impl fmt::Debug for StillMounted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StillMounted")
            .field("mounting", &self.mounting)
            .field("directory", &self.directory)
            .field("detach_error", &self.detach_error)
            .field("forced", &self.forced)
            .finish_non_exhaustive()
    }
}
impl fmt::Display for StillMounted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.detach_error {
            Some(Errno::ESTALE) => write!(
                f,
                "cannot verify original mount identity or detach at {}; check the mount table",
                self.directory.display()
            ),
            Some(errno) => write!(
                f,
                "mount point {} is still mounted after forced abort and lazy detach ({errno}); \
                 detach manually with `{}`",
                self.directory.display(),
                self.manual_hint()
            ),
            None => write!(
                f,
                "mount point {} is still mounted after forced abort and lazy detach; \
                 detach manually with `{}`",
                self.directory.display(),
                self.manual_hint()
            ),
        }
    }
}

/// Handles for a detached session whose receive loops or requests did not
/// finish within `drain_wait`; finished asynchronously by a cleanup thread.
pub struct PendingCleanup {
    pub(super) owner: Option<JoinHandle<SessionOutcome>>,
    pub(super) watcher: Option<JoinHandle<()>>,
    pub(super) queue: MountRequests,
    pub(super) directory: PathBuf,
}
impl PendingCleanup {
    /// Joins remaining session threads, finishes the request lane.
    /// The mount path can already belong to a new session.
    pub fn finish(mut self) {
        if let Some(owner) = self.owner.take() {
            let _ = owner.join();
        }
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.join();
        }
        let _ = self.queue.finish();
    }
}
impl fmt::Debug for PendingCleanup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingCleanup")
            .field("directory", &self.directory)
            .field("owner_pending", &self.owner.is_some())
            .field("watcher_pending", &self.watcher.is_some())
            .finish()
    }
}

/// Connection-drained receipt: the mount is detached from the kernel mount
/// table; when `pending` is `None`, every created loop joined and the request
/// owner was released synchronously.
#[derive(Debug)]
pub struct Drained {
    pub mount: KernelMount,
    pub directory: PathBuf,
    /// Original loop/cleanup outcomes; absent when no loop was ever created or
    /// when background cleanup took ownership via `pending`.
    pub outcome: Option<SessionOutcome>,
    pub work: MountWork,
    pub opcodes: OpcodeWork,
    /// The one removal attempt of the now unmounted directory; `Ok` with
    /// no attempt for an adopted directory, which is kept.
    pub removed: io::Result<()>,
    /// Present when forced abort/stop ran on this connection.
    pub forced: Option<Forced>,
    /// Requests of this mount that ended on a failed base demand: the count
    /// with the first and the most recent original cause.
    pub failed_demands: FailedDemands,
    /// Present only when a worker remained blocked past `drain_wait` after a
    /// verified detach; the daemon hands this to a background cleanup thread.
    pub pending: Option<PendingCleanup>,
}
impl Drained {
    /// Joined is disposal; clean additionally requires successful synchronous loops.
    pub fn clean(&self) -> bool {
        self.pending.is_none()
            && self.removed.is_ok()
            && self.outcome.as_ref().is_none_or(SessionOutcome::is_clean)
    }
}
