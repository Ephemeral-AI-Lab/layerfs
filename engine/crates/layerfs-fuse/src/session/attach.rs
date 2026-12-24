//! One attach attempt: direct mount, handshake and all-loop serving evidence.
use super::state::{
    AttachFailure, AttachPhase, AttachRemainder, DetachAttempt, KernelSession, SessionConfig,
    RECEIVE_LOOPS,
};
use crate::{
    attributes::Identity,
    mount::{self, Mounting},
    request::KernelFilesystem,
    MountRequests,
};
use fuser::{Config, Session, SessionACL, SessionMonitor, SessionPhase};
use layerfs_vfs::ports::mount::MountServices;
use std::{fs, io, sync::Arc, thread, time::Duration};

impl KernelSession {
    /// Serving is returned only after the kernel mount exists, the handshake
    /// completed and every receive loop entered. Neither a successful spawn nor
    /// a filesystem probe substitutes for that evidence. A failure after the
    /// mount call makes exactly one detach attempt and reports what remains.
    pub fn attach(
        config: SessionConfig,
        queue: MountRequests,
        services: Arc<dyn MountServices>,
        identity: Identity,
    ) -> Result<Self, Box<AttachFailure>> {
        // An adopted directory is neither created nor removed here.
        let owned = !config.adopted;
        let unmounted = |phase, cause, directory: bool, queue: &MountRequests| {
            let directory = (directory && owned)
                .then(|| fs::remove_dir(&config.directory).err())
                .flatten();
            let lane = queue.stop_receive().and_then(|()| queue.finish()).err();
            Box::new(AttachFailure {
                phase,
                cause,
                mounted: false,
                remainder: if directory.is_none() && lane.is_none() {
                    AttachRemainder::Disposed(None)
                } else {
                    AttachRemainder::Unmounted { directory, lane }
                },
            })
        };
        let filesystem = match KernelFilesystem::new(
            queue.clone(),
            services,
            identity,
            config.writeback,
            config.io_uring,
        ) {
            Ok(filesystem) => filesystem,
            Err(error) => {
                return Err(unmounted(
                    AttachPhase::Filesystem,
                    io::Error::other(error),
                    false,
                    &queue,
                ))
            }
        };
        if owned {
            if let Err(cause) = mount::create_directory(&config.directory) {
                return Err(unmounted(AttachPhase::Directory, cause, false, &queue));
            }
        }
        let device = match config.mounting {
            Mounting::Direct => {
                let device = match mount::open_device() {
                    Ok(device) => device,
                    Err(cause) => return Err(unmounted(AttachPhase::Device, cause, true, &queue)),
                };
                if let Err(errno) = mount::attach(
                    &device,
                    &config.directory,
                    config.owner_uid,
                    config.owner_gid,
                ) {
                    return Err(unmounted(AttachPhase::Mount, errno.into(), true, &queue));
                }
                device
            }
            // The helper opens the device, mounts and hands it back. A
            // refusal says whether anything of it may remain.
            Mounting::User => match mount::attach_user(&config.directory, config.allow_other) {
                Ok(device) => device,
                Err(refused) if refused.settled => {
                    return Err(unmounted(AttachPhase::Mount, refused.cause, true, &queue))
                }
                Err(refused) => {
                    let lane = queue.stop_receive().and_then(|()| queue.finish()).err();
                    return Err(Box::new(AttachFailure {
                        phase: AttachPhase::Mount,
                        cause: refused.cause,
                        mounted: false,
                        remainder: AttachRemainder::Helper { lane },
                    }));
                }
            },
        };
        let negotiated = filesystem.negotiation();
        let deferred = filesystem.deferred();
        let writeouts = filesystem.writeouts();
        let mut session = Self {
            mount: queue.identity(),
            directory: config.directory.clone(),
            adopted: config.adopted,
            mounting: config.mounting,
            removed: None,
            accounting: filesystem.accounting(),
            fence: queue.fence(),
            queue,
            negotiation: None,
            entry: None,
            abort: None,
            aborted: Arc::default(),
            forced_detach: DetachAttempt::NotAttempted,
            monitor: None,
            owner: None,
            watcher: None,
            outcome: None,
            detached: Arc::default(),
            drain_wait: config.drain_wait,
            invalidator: None,
            writeouts,
        };
        let mut options = Config::default();
        // Kernel permission checks, not a library uid filter, decide access:
        // with `allow_other` (direct) the command identity differs from the
        // mount owner; without it (user) only the owner's identity enters,
        // and a user mount that asked for it admits others too (#1207).
        options.acl = SessionACL::All;
        // Ring mode uses these as callback service workers; its queue count
        // comes from online CPUs, so keep the ordinary request concurrency.
        options.n_threads = Some(RECEIVE_LOOPS);
        options.io_uring = config.io_uring;
        // The session takes the only descriptor: losing it aborts the connection.
        let kernel = match Session::from_fd(filesystem, device, SessionACL::All, options) {
            Ok(kernel) => kernel,
            Err(cause) => return Err(session.abandon(AttachPhase::Handshake, cause)),
        };
        session.negotiation = negotiated.get().copied();
        let invalidator = super::Invalidator::new(kernel.notifier(), identity);
        session.invalidator = Some(invalidator.clone());
        let owner_id = session.mount.owner_id();
        // Started before any request is served; it ends with the callbacks.
        if let Err(cause) = deferred.serve(invalidator, format!("layerfs-pages-{owner_id}")) {
            drop(kernel);
            return Err(session.abandon(AttachPhase::Spawn, cause));
        }
        let runner = kernel.into_runner();
        let monitor = runner.monitor();
        session.monitor = Some(monitor.clone());
        match thread::Builder::new()
            .name(format!("layerfs-mount-{owner_id}"))
            .spawn(move || runner.run())
        {
            Ok(owner) => session.owner = Some(owner),
            Err(cause) => {
                // The unspawned closure dropped the runner and its descriptor.
                session.monitor = None;
                return Err(session.abandon(AttachPhase::Spawn, cause));
            }
        }
        let fence = session.queue.clone();
        let watched = monitor.clone();
        match thread::Builder::new()
            .name(format!("layerfs-fence-{owner_id}"))
            .spawn(move || fence_first_exit(watched, fence))
        {
            Ok(watcher) => session.watcher = Some(watcher),
            Err(cause) => return Err(session.abandon(AttachPhase::Spawn, cause)),
        }
        let loops = monitor.wait_ready(config.ready_wait);
        if loops.phase != SessionPhase::Serving || loops.entered != loops.configured {
            let cause = io::Error::other(format!("receive loops not serving: {loops:?}"));
            return Err(session.abandon(AttachPhase::Serving, cause));
        }
        if session.negotiation.is_none() {
            let cause = io::Error::other("completed handshake recorded no negotiation");
            return Err(session.abandon(AttachPhase::Receipt, cause));
        }
        let entry = match mount::mount_entry(&session.directory) {
            Ok(entry) => entry,
            Err(cause) => return Err(session.abandon(AttachPhase::Receipt, cause)),
        };
        match mount::abort_control(&entry, &config.control) {
            Ok(abort) => session.abort = abort,
            // Best effort for an ordinary user: the kernel gives a
            // connection's control files to its mount owner, but a refused
            // open leaves forced unmount unavailable rather than the mount.
            Err(cause)
                if config.mounting == Mounting::User
                    && cause.kind() == io::ErrorKind::PermissionDenied => {}
            Err(cause) => return Err(session.abandon(AttachPhase::Receipt, cause)),
        }
        session.entry = Some(entry);
        Ok(session)
    }
    /// The mount exists: one detach attempt, then the ordinary complete drain.
    fn abandon(mut self, phase: AttachPhase, cause: io::Error) -> Box<AttachFailure> {
        let remainder = match self.detach() {
            Ok(super::Detach::Detached) => match self.drain() {
                Ok(drained) => AttachRemainder::Disposed(Some(drained)),
                Err(undrained) => AttachRemainder::Retained(undrained),
            },
            Ok(super::Detach::Busy) | Err(_) => {
                AttachRemainder::Retained(Box::new(super::Undrained {
                    loops: self.monitor.as_ref().map(SessionMonitor::snapshot),
                    failed_demands: self.fence.failed_demands(),
                    session: self,
                    stage: super::DrainStage::Detach,
                    work: None,
                    lane: None,
                    panic: None,
                    forced: None,
                }))
            }
        };
        let cause = if phase == AttachPhase::Serving {
            io_uring_receiver_error(&remainder).unwrap_or(cause)
        } else {
            cause
        };
        Box::new(AttachFailure {
            phase,
            cause,
            mounted: true,
            remainder,
        })
    }
}
/// A failed ring registration is a receiver outcome, not wait_ready's generic
/// serving observation. Preserve the original outcome in Drained and copy its
/// errno as the attach cause; a retained session instead keeps custody.
fn io_uring_receiver_error(remainder: &AttachRemainder) -> Option<io::Error> {
    let AttachRemainder::Disposed(Some(drained)) = remainder else {
        return None;
    };
    drained
        .outcome
        .as_ref()?
        .receivers
        .iter()
        .find_map(|receiver| match &receiver.result {
            Ok(Err(error)) if mount::io_uring_absent(error) => {
                error.raw_os_error().map(io::Error::from_raw_os_error)
            }
            _ => None,
        })
}
/// The first receiver exit or unwind refuses later receives and wakes every
/// drain waiter. It depends on no request capacity, kernel
/// request or polling interval: only this session's own lifecycle event.
fn fence_first_exit(monitor: SessionMonitor, queue: MountRequests) {
    let mut loops = monitor.snapshot();
    while !matches!(loops.phase, SessionPhase::Stopping | SessionPhase::Joined) {
        loops = monitor.wait_for_change(loops.revision, Duration::MAX);
    }
    // A request owner already released by a completed drain has no waiter to wake.
    let _ = queue.stop_receive();
}
