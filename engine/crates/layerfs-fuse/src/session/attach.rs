//! One attach attempt: direct mount, handshake and all-loop serving evidence.
use super::state::{
    AttachFailure, AttachPhase, AttachRemainder, KernelSession, SessionConfig, RECEIVE_LOOPS,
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
    /// mount call detaches only a verified mount and reports what remains.
    pub fn attach(
        config: SessionConfig,
        queue: MountRequests,
        services: Arc<dyn MountServices>,
        identity: Identity,
    ) -> Result<Self, Box<AttachFailure>> {
        Self::attach_inner(config, queue, services, identity, false)
    }

    /// Daemon mounts need an abort control for every terminal unmount.
    /// Standalone callers of `attach` can still use plain detach.
    pub fn attach_with_abort(
        config: SessionConfig,
        queue: MountRequests,
        services: Arc<dyn MountServices>,
        identity: Identity,
    ) -> Result<Self, Box<AttachFailure>> {
        Self::attach_inner(config, queue, services, identity, true)
    }

    fn attach_inner(
        config: SessionConfig,
        queue: MountRequests,
        services: Arc<dyn MountServices>,
        identity: Identity,
        require_abort: bool,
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
            config.directory.clone(),
            services,
            identity,
            config.writeback,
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
        let owned_directory = if owned {
            if let Err(cause) = mount::create_directory(&config.directory) {
                return Err(unmounted(AttachPhase::Directory, cause, false, &queue));
            }
            match fs::File::open(&config.directory) {
                Ok(directory) => Some(directory),
                Err(cause) => return Err(unmounted(AttachPhase::Directory, cause, true, &queue)),
            }
        } else {
            None
        };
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
            owned_directory,
            mounting: config.mounting,
            removed: None,
            accounting: filesystem.accounting(),
            fence: queue.fence(),
            queue,
            negotiation: None,
            entry: None,
            abort: None,
            aborted: Arc::default(),
            forced_attempted: false,
            monitor: None,
            owner: None,
            watcher: None,
            outcome: None,
            detached: Arc::default(),
            drain_wait: config.drain_wait,
            invalidator: None,
            writeouts,
        };
        // Record the mount before handshake or spawning can fail. A missing
        // or ambiguous identity never authorizes a path-based detach.
        let private = owned && config.mounting == Mounting::Direct;
        let proof = match mount::Identity::capture(&session.directory, private) {
            Ok(proof) => proof,
            Err(cause) => return Err(session.keep_unverified(cause)),
        };
        let mut options = Config::default();
        // Kernel permission checks, not a library uid filter, decide access:
        // with `allow_other` (direct) the command identity differs from the
        // mount owner; without it (user) only the owner's identity enters,
        // and a user mount that asked for it admits others too (#1207).
        options.acl = SessionACL::All;
        options.n_threads = Some(RECEIVE_LOOPS);
        // The session takes the only descriptor: losing it aborts the connection.
        let kernel = match Session::from_fd(filesystem, device, SessionACL::All, options) {
            Ok(kernel) => kernel,
            Err(cause) => return Err(session.abandon_with(proof, AttachPhase::Handshake, cause)),
        };
        session.negotiation = negotiated.get().copied();
        let invalidator = super::Invalidator::new(kernel.notifier(), identity);
        session.invalidator = Some(invalidator.clone());
        let owner_id = session.mount.owner_id();
        // Started before any request is served; it ends with the callbacks.
        if let Err(cause) = deferred.serve(invalidator, format!("layerfs-pages-{owner_id}")) {
            drop(kernel);
            return Err(session.abandon_with(proof, AttachPhase::Spawn, cause));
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
                return Err(session.abandon_with(proof, AttachPhase::Spawn, cause));
            }
        }
        let fence = session.queue.clone();
        let watched = monitor.clone();
        match thread::Builder::new()
            .name(format!("layerfs-fence-{owner_id}"))
            .spawn(move || fence_first_exit(watched, fence))
        {
            Ok(watcher) => session.watcher = Some(watcher),
            Err(cause) => return Err(session.abandon_with(proof, AttachPhase::Spawn, cause)),
        }
        let loops = monitor.wait_ready(config.ready_wait);
        if loops.phase != SessionPhase::Serving || loops.entered != RECEIVE_LOOPS {
            let cause = io::Error::other(format!("receive loops not serving: {loops:?}"));
            return Err(session.abandon_with(proof, AttachPhase::Serving, cause));
        }
        if session.negotiation.is_none() {
            let cause = io::Error::other("completed handshake recorded no negotiation");
            return Err(session.abandon_with(proof, AttachPhase::Receipt, cause));
        }
        let (entry, root) = match mount::entries(&session.directory, Some(&config.control)) {
            Ok(pair) => pair,
            Err(cause) => return Err(session.keep_unverified(cause)),
        };
        if !proof.matches(&entry) {
            return Err(session.keep_unverified(io::Error::other("mount changed during attach")));
        }
        let abort = mount::abort_control(&entry, &config.control, root);

        match abort {
            Ok(None) if require_abort => {
                let cause =
                    io::Error::new(io::ErrorKind::NotFound, "FUSE abort control unavailable");
                return Err(session.abandon_with(
                    mount::Identity::Recorded(entry),
                    AttachPhase::Abort,
                    cause,
                ));
            }
            Ok(abort) => session.abort = abort,
            Err(cause) if require_abort => {
                return Err(session.abandon_with(
                    mount::Identity::Recorded(entry),
                    AttachPhase::Abort,
                    cause,
                ))
            }
            Err(cause)
                if config.mounting == Mounting::User
                    && cause.kind() == io::ErrorKind::PermissionDenied => {}
            Err(cause) => {
                return Err(session.abandon_with(
                    mount::Identity::Recorded(entry),
                    AttachPhase::Receipt,
                    cause,
                ))
            }
        }

        session.entry = Some(entry);
        Ok(session)
    }

    fn keep_unverified(self, cause: io::Error) -> Box<AttachFailure> {
        let _ = self.queue.stop_service();
        let mounting = self.mounting;
        let directory = self.directory.clone();
        Box::new(AttachFailure {
            phase: AttachPhase::Receipt,
            cause,
            mounted: true,
            remainder: AttachRemainder::StillMounted(Box::new(super::StillMounted {
                session: self,
                mounting,
                directory,
                detach_error: Some(nix::errno::Errno::ESTALE),
                forced: None,
            })),
        })
    }

    /// Drop the identity pin before detach so it cannot keep the mount busy.
    fn abandon_with(
        mut self,
        proof: mount::Identity,
        phase: AttachPhase,
        cause: io::Error,
    ) -> Box<AttachFailure> {
        let current = mount::mount_entry(&self.directory)
            .ok()
            .filter(|row| proof.matches(row));
        self.entry = current;
        self.abandon(phase, cause)
    }

    /// The mount exists: abort, lazy detach, and bounded local cleanup.
    pub fn abandon(self, phase: AttachPhase, cause: io::Error) -> Box<AttachFailure> {
        let remainder = match self.force_unmount() {
            Ok(drained) => AttachRemainder::Disposed(Some(drained)),
            Err(still_mounted) => AttachRemainder::StillMounted(still_mounted),
        };
        Box::new(AttachFailure {
            phase,
            cause,
            mounted: true,
            remainder,
        })
    }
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
