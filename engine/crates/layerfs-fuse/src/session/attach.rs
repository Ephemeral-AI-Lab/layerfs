//! One attach attempt: direct mount, handshake and all-loop serving evidence.
use super::state::{AttachFailure, AttachPhase, KernelSession, SessionConfig, RECEIVE_LOOPS};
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
    /// Standalone callers of `attach` may go without one; their teardown is
    /// `force_unmount` as well.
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
        let unmounted = |phase, cause, remove: bool, settled: bool| {
            let directory_error = (settled && remove && owned)
                .then(|| fs::remove_dir(&config.directory).err())
                .flatten();
            Box::new(AttachFailure {
                phase,
                cause,
                teardown: None,
                helper_unsettled: !settled,
                lane_error: queue.stop_receive().and_then(|()| queue.finish()).err(),
                directory_error,
            })
        };
        let filesystem = KernelFilesystem::new(
            queue.clone(),
            config.directory.clone(),
            services,
            identity,
            config.writeback,
        )
        .map_err(|error| {
            unmounted(
                AttachPhase::Filesystem,
                io::Error::other(error),
                false,
                true,
            )
        })?;
        let owned_directory = if owned {
            mount::create_directory(&config.directory)
                .map_err(|cause| unmounted(AttachPhase::Directory, cause, false, true))?;
            Some(
                mount::MountDirectory::open(&config.directory)
                    .map_err(|cause| unmounted(AttachPhase::Directory, cause, true, true))?,
            )
        } else {
            None
        };
        let device = match config.mounting {
            Mounting::Direct => {
                let device = mount::open_device()
                    .map_err(|cause| unmounted(AttachPhase::Device, cause, true, true))?;
                mount::attach(
                    &device,
                    &config.directory,
                    config.owner_uid,
                    config.owner_gid,
                )
                .map_err(|errno| unmounted(AttachPhase::Mount, errno.into(), true, true))?;
                device
            }
            Mounting::User => {
                mount::attach_user(&config.directory, config.allow_other).map_err(|refused| {
                    unmounted(AttachPhase::Mount, refused.cause, true, refused.settled)
                })?
            }
        };
        let negotiated = filesystem.negotiation();
        let deferred = filesystem.deferred();
        let writeouts = filesystem.writeouts();
        let mut session = Self {
            mount: queue.identity(),
            directory: config.directory.clone(),
            owned_directory,
            mounting: config.mounting,
            accounting: filesystem.accounting(),
            fence: queue.fence(),
            queue,
            negotiation: None,
            entry: None,
            abort: None,
            aborted: Arc::default(),
            monitor: None,
            owner: None,
            watcher: None,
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
        AttachFailure::mounted(
            AttachPhase::Receipt,
            cause,
            Err(self.still_mounted(Some(nix::errno::Errno::ESTALE))),
        )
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
        AttachFailure::mounted(phase, cause, self.force_unmount())
    }
}
impl AttachFailure {
    fn mounted(
        phase: AttachPhase,
        cause: io::Error,
        teardown: super::state::Teardown,
    ) -> Box<Self> {
        Box::new(Self {
            phase,
            cause,
            teardown: Some(teardown),
            helper_unsettled: false,
            lane_error: None,
            directory_error: None,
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
