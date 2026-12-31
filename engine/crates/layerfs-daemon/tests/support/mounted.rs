//! One real kernel serving assembly over an installed Store, for mounted proofs.
#[path = "kernel/fusectl.rs"]
#[allow(dead_code)]
pub(crate) mod fusectl;
use layerfs_daemon::{
    store::Store,
    workspace::{Failure, KernelConfig, KernelServing, Service, Success},
    Owner, OwnerConfig,
};
use layerfs_history::{BranchId, WorkspaceId};
use layerfs_protocol::daemon::{ReadyMount, Reply, Request, WorkspaceStatus, WorkspaceToken};
use nix::unistd::{Gid, Uid};
use std::{
    cell::Cell,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

/// Runtime command identity: every inode's owner, never the mount owner.
pub const COMMAND: u32 = 65534;
pub const READ_HANDLES: usize = 4;
/// How long a teardown waits for its loops and requests to end.
pub const DRAIN_WAIT: Duration = Duration::from_secs(3);
/// F-046: a process forked by any thread of the test process copies the
/// whole descriptor table and, until its exec closes the copies, holds every
/// mount file another thread had open at that moment. A detach in that
/// window is the kernel's correct EBUSY. So a test process runs one mounted
/// test at a time: a Harness holds this gate for its whole life, and nested
/// Harnesses on the same thread share it.
static GATE: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());
thread_local!(static HELD: Cell<bool> = const { Cell::new(false) });
/// Owns the gate only when it took it; a nested take on the holding thread
/// owns nothing.
pub struct Serial(bool);
impl Serial {
    /// Bounded: a gate held beyond the test ceiling is a leaked Harness.
    pub fn take() -> Self {
        if HELD.with(Cell::get) {
            return Self(false);
        }
        let (lock, free) = &GATE;
        let taken = lock.lock().unwrap_or_else(|e| e.into_inner());
        let (mut taken, wait) = free
            .wait_timeout_while(taken, Duration::from_secs(110), |taken| *taken)
            .unwrap_or_else(|e| e.into_inner());
        assert!(!wait.timed_out(), "mounted test gate held for 110 s");
        *taken = true;
        HELD.with(|held| held.set(true));
        Self(true)
    }
}
impl Drop for Serial {
    fn drop(&mut self) {
        if self.0 {
            HELD.with(|held| held.set(false));
            let (lock, free) = &GATE;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = false;
            free.notify_one();
        }
    }
}
pub struct Harness {
    pub owner: Owner,
    pub serving: Arc<KernelServing>,
    pub service: Arc<Service>,
    pub mounts: PathBuf,
    pub branch: BranchId,
    /// Dropped last, after the service and serving it outlives.
    _serial: Serial,
}
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MountWork {
    pub loops_configured: u16,
    pub loops_entered: u16,
    pub loops_exited: u16,
    pub loops_joined: u16,
    pub active: u32,
    pub retained: usize,
    pub completed: u64,
    pub served: u64,
    pub inline: u64,
    pub refused: u64,
    pub terminal: u64,
    pub forget_units: u64,
}

pub fn mount_work(service: &Service, token: WorkspaceToken) -> Option<MountWork> {
    let facts = service.observed_kernel(token).ok()??.facts();
    let lane = facts.work.ok()?;
    let loops = facts.loops?;
    Some(MountWork {
        loops_configured: loops.configured.try_into().unwrap(),
        loops_entered: loops.entered.try_into().unwrap(),
        loops_exited: loops.exited.try_into().unwrap(),
        loops_joined: loops.joined.try_into().unwrap(),
        active: lane.active.try_into().unwrap(),
        retained: lane.retained,
        completed: lane.completed,
        served: facts.opcodes.served,
        inline: facts.opcodes.inline,
        refused: facts.opcodes.refused,
        terminal: facts.opcodes.terminal,
        forget_units: facts.opcodes.forget_units,
    })
}

impl Harness {
    pub fn mount_work(&self, token: WorkspaceToken) -> MountWork {
        mount_work(&self.service, token).expect("serving FUSE session")
    }

    pub fn new(store: Arc<Store>, directory: &Path, branch: BranchId) -> Self {
        Self::with_profile_command(
            store,
            directory,
            branch,
            layerfs_overlay::ProfileConfig::default(),
            (COMMAND, COMMAND),
        )
    }
    /// [`Self::new`] whose mounted files are shown as `command`'s owner: the
    /// identity an imported index records for them.
    pub fn with_command(
        store: Arc<Store>,
        directory: &Path,
        branch: BranchId,
        (command_uid, command_gid): (u32, u32),
    ) -> Self {
        Self::with_profile_command(
            store,
            directory,
            branch,
            layerfs_overlay::ProfileConfig::default(),
            (command_uid, command_gid),
        )
    }
    /// [`Self::new`] whose overlay files use `profile` (a page quota, say).
    pub fn with_profile(
        store: Arc<Store>,
        directory: &Path,
        branch: BranchId,
        profile: layerfs_overlay::ProfileConfig,
    ) -> Self {
        Self::with_profile_command_mounting(
            store,
            directory,
            branch,
            profile,
            (COMMAND, COMMAND),
            layerfs_fuse::mount::Mounting::Direct,
        )
    }
    /// [`Self::with_command`] using an explicit kernel mount route (`Direct` or
    /// `User` via `fusermount3`).
    pub fn with_mounting(
        store: Arc<Store>,
        directory: &Path,
        branch: BranchId,
        command: (u32, u32),
        mounting: layerfs_fuse::mount::Mounting,
    ) -> Self {
        Self::with_profile_command_mounting(
            store,
            directory,
            branch,
            layerfs_overlay::ProfileConfig::default(),
            command,
            mounting,
        )
    }
    /// [`Self::new`] whose drain and Join waits end after `drain_wait`, for a
    /// test that stages a teardown which cannot drain.
    pub fn with_drain_wait(
        store: Arc<Store>,
        directory: &Path,
        branch: BranchId,
        drain_wait: Duration,
    ) -> Self {
        Self::built(
            store,
            directory,
            branch,
            layerfs_overlay::ProfileConfig::default(),
            (COMMAND, COMMAND),
            drain_wait,
            layerfs_fuse::mount::Mounting::Direct,
        )
    }
    fn with_profile_command(
        store: Arc<Store>,
        directory: &Path,
        branch: BranchId,
        profile: layerfs_overlay::ProfileConfig,
        command: (u32, u32),
    ) -> Self {
        Self::with_profile_command_mounting(
            store,
            directory,
            branch,
            profile,
            command,
            layerfs_fuse::mount::Mounting::Direct,
        )
    }
    fn with_profile_command_mounting(
        store: Arc<Store>,
        directory: &Path,
        branch: BranchId,
        profile: layerfs_overlay::ProfileConfig,
        command: (u32, u32),
        mounting: layerfs_fuse::mount::Mounting,
    ) -> Self {
        Self::built(
            store, directory, branch, profile, command, DRAIN_WAIT, mounting,
        )
    }
    fn built(
        store: Arc<Store>,
        directory: &Path,
        branch: BranchId,
        profile: layerfs_overlay::ProfileConfig,
        (command_uid, command_gid): (u32, u32),
        drain_wait: Duration,
        mounting: layerfs_fuse::mount::Mounting,
    ) -> Self {
        let serial = Serial::take();
        fusectl::mount();
        let owner = Owner::start(
            &directory.join("overlay.sqlite"),
            profile,
            OwnerConfig::default(),
        )
        .unwrap();
        let mounts = directory.join("mounts");
        fs::create_dir(&mounts).unwrap();
        fs::set_permissions(&mounts, fs::Permissions::from_mode(0o755)).unwrap();
        let serving = Arc::new(
            KernelServing::start(KernelConfig {
                mounts: mounts.clone(),
                owner_uid: Uid::effective().as_raw(),
                owner_gid: Gid::effective().as_raw(),
                command_uid,
                command_gid,
                ready_wait: Duration::from_secs(3),
                drain_wait,
                control: layerfs_fuse::mount::CONTROL.into(),
                mounting,
            })
            .unwrap(),
        );
        let service = Arc::new(Service::with_kernel(store, &owner, serving.clone()));
        Self {
            owner,
            serving,
            service,
            mounts,
            branch,
            _serial: serial,
        }
    }
    pub fn bind(&self, tag: u8) -> WorkspaceToken {
        let workspace = WorkspaceId::from_authority([tag; 32]).unwrap();
        match self
            .service
            .execute_control(&Request::Mount {
                workspace,
                target: layerfs_protocol::daemon::BindTarget::Id(self.branch),
                place: layerfs_protocol::daemon::MountPlace::default(),
            })
            .unwrap()
            .reply
        {
            Reply::Bound { token, .. } => token,
            other => panic!("{other:?}"),
        }
    }
    pub fn try_attach(&self, token: WorkspaceToken) -> Result<Success, Failure> {
        self.service.execute_control(&Request::attach(token))
    }
    pub fn attach(&self, token: WorkspaceToken) -> ReadyMount {
        match self.try_attach(token).unwrap().reply {
            Reply::Ready(ready) => *ready,
            other => panic!("{other:?}"),
        }
    }
    pub fn mount(&self, tag: u8) -> ReadyMount {
        self.attach(self.bind(tag))
    }
    /// One Attach with an explicit kernel cache profile, attempted once.
    pub fn try_attach_with(
        &self,
        token: WorkspaceToken,
        writeback: bool,
    ) -> Result<Success, Failure> {
        self.service.execute_control(&Request::Attach {
            token,
            writeback,
            name: None,
            target: None,
            allow_other: false,
        })
    }
    /// One Attach at an explicit mount target, attempted once.
    pub fn try_attach_at(&self, token: WorkspaceToken, target: &Path) -> Result<Success, Failure> {
        self.service.execute_control(&Request::Attach {
            token,
            writeback: false,
            name: None,
            target: Some(target.display().to_string()),
            allow_other: false,
        })
    }
    /// A new Workspace mounted with the kernel writeback cache; Ready on return.
    pub fn mount_writeback(&self, tag: u8) -> ReadyMount {
        match self.try_attach_with(self.bind(tag), true).unwrap().reply {
            Reply::Ready(ready) => *ready,
            other => panic!("{other:?}"),
        }
    }
    /// One Drain, attempted once.
    pub fn try_drain(&self, token: WorkspaceToken) -> Result<Success, Failure> {
        self.service.execute_control(&Request::Drain(token))
    }
    /// The Workspace's own engine row, observed on its owner as the
    /// daemon's Status observes it; its revision, capture and base readers
    /// are not part of the control Status record. `None` when the
    /// Workspace is closing or the owner refuses the observation.
    pub fn try_local(&self, token: WorkspaceToken) -> Option<layerfs_overlay::WorkspaceState> {
        let route = self.service.operation(token).ok()?.workspace().route();
        self.owner.client().observe_state(route).ok()
    }
    /// [`Self::try_local`] of a Workspace whose row must be observable.
    pub fn local(&self, token: WorkspaceToken) -> layerfs_overlay::WorkspaceState {
        self.try_local(token).expect("local row")
    }
    pub fn status(&self, token: WorkspaceToken) -> WorkspaceStatus {
        match self
            .service
            .execute_control(&Request::Status(token))
            .unwrap()
            .reply
        {
            Reply::Status(status) => *status,
            other => panic!("{other:?}"),
        }
    }
    pub fn mounted(&self, token: WorkspaceToken) -> bool {
        self.status(token).kernel.unwrap().mounted
    }
    /// One product control Commit: the captured namespace producer through
    /// `execute_control`, attempted once on the caller's thread.
    pub fn try_commit(&self, token: WorkspaceToken) -> Result<Success, Failure> {
        self.service.execute_control(&Request::Commit(
            layerfs_protocol::daemon::CommitControl {
                caller: None,
                token,
                force: false,
                message: None,
                expected: None,
            },
            None,
        ))
    }
    pub fn release(&self, token: WorkspaceToken) -> Result<Success, Failure> {
        self.service
            .execute_control(&Request::ReleaseUnattached(token))
    }
    pub fn try_unmount(&self, token: WorkspaceToken) -> Result<Success, Failure> {
        self.service.unmount(token)
    }
    /// Terminal success with its complete receipts checked.
    pub fn unmount(&self, ready: &ReadyMount) -> Success {
        let done = self.try_unmount(ready.token).unwrap();
        let Reply::ForceUnmounted(closed) = &done.reply else {
            panic!("unexpected unmount reply: {:?}", done.reply);
        };
        assert_eq!(closed.token, ready.token);
        if let Some(receipt) = &done.kernel {
            assert_eq!((receipt.work.active, receipt.work.retained), (0, 0));
        } else {
            assert_eq!(
                closed.cleanup,
                layerfs_protocol::daemon::ForcedCleanup::Held
            );
            until("deferred close retires this generation", || {
                matches!(
                    self.service.execute_control(&Request::Status(ready.token)),
                    Err(Failure::Rejected(
                        layerfs_protocol::daemon::ControlCode::Missing,
                        _
                    ))
                )
            });
        }
        assert!(mount_entry(&ready.directory).is_none());
        assert!(!Path::new(&ready.directory).exists());
        done
    }
    /// Workspace maintained engine counts, observed through a live route.
    pub fn engine(&self, through: WorkspaceToken) -> layerfs_overlay::StoredCounts {
        self.engine_resources(through).counts
    }
    /// SQL and memory remain distinct observations of the original job.
    pub fn engine_resources(&self, through: WorkspaceToken) -> layerfs_overlay::Resources {
        let operation = self.service.operation(through).unwrap();
        operation.overlay().resources().unwrap()
    }

    /// Stops a daemon that keeps a failed Workspace. The stop reports its original retained failure.
    pub fn stop_retained(self) {
        drop(self.service);
        drop(self.serving);
        println!("HARNESS_STOP retained={:?}", self.owner.stop().err());
    }
    pub fn stop(self) {
        drop(self.service);
        drop(self.serving);
        self.owner.stop().unwrap();
    }
}
/// The doctor's registry generation, a hash over every entry's internal
/// control epoch (the Status record no longer carries one): equal before
/// and after means no entry changed in between. `None` when the registry
/// admission is busy.
pub fn doctor_generation(service: &Service) -> Option<String> {
    let call = Request::Sdk(layerfs_protocol::sdk::SdkCall {
        method: "sandbox.doctor_workspaces".into(),
        args: layerfs_protocol::sdk::SdkValue::map([]),
    });
    match service.execute_control(&call).ok()?.reply {
        Reply::Sdk(page) => page.get_text("generation").map(str::to_owned),
        _ => None,
    }
}
/// A bounded observation loop for asynchronous kernel or maintenance effects.
pub fn until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "bounded observation expired: {what}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}
#[derive(Debug)]
pub struct Entry {
    pub filesystem: String,
    pub source: String,
    pub options: String,
    pub super_options: String,
}
/// Independent kernel observation of the mount table; no daemon cooperation.
pub fn mount_entry(directory: &str) -> Option<Entry> {
    let table = fs::read_to_string("/proc/self/mountinfo").unwrap();
    table.lines().rev().find_map(|line| {
        let (before, after) = line.split_once(" - ")?;
        let fields: Vec<&str> = before.split(' ').collect();
        if fields.get(4) != Some(&directory) {
            return None;
        }
        let mut tail = after.split(' ');
        Some(Entry {
            filesystem: tail.next()?.to_owned(),
            source: tail.next()?.to_owned(),
            super_options: tail.next()?.to_owned(),
            options: fields.get(5)?.to_string(),
        })
    })
}
