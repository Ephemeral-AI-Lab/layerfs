//! NFS kernel serving: the native route's mount entry, beside FUSE.
//!
//! Each Attach serves the Workspace's engine mount as one loopback NFSv3
//! export (`layerfs-nfs`) on a fresh port, then has the host's own NFS client
//! mount it on the Workspace's mount directory with the configured helper
//! (`mount_nfs` on macOS). The registry keeps the export as the entry's
//! kernel half; the Workspace API, its control records and every engine and
//! Store step are the ones the FUSE route uses:
//!
//! - Ready carries the same receipt record; an NFS receipt is recognized by
//!   `abi_major == 0`, and its `mount_id` is the export's TCP port.
//! - Commit first has the client write back what it buffered (the flush
//!   helper, else the export volume's own flush: `sync_volume_np(...,
//!   SYNC_VOLUME_WAIT)` on macOS, `sync(2)` elsewhere) and closes the
//!   export's implicit file descriptors, then runs the unchanged Commit. A Commit that installed
//!   another root closes the export's descriptors again; the client
//!   revalidates attributes on its own schedule (close-to-open, `actimeo`).
//! - Unmount asks the helper to unmount (a busy answer is reversible and the
//!   export keeps serving), then stops the export (every connection joined,
//!   every reference and descriptor given back), revokes the engine mount
//!   and runs the one logical Close. A step that is not established keeps
//!   the export and its engine mount in the entry, as FUSE custody is kept.
//!   A helper that failed or ran out of time is judged by the host's mount
//!   table, never by the mount itself: only a mount Attach saw listed there,
//!   and only an ordinary (not lazy) helper, can be known gone
//!   (`export_helper::listed`, `Helper::lazy`).
//! - ForceUnmount runs the forced helper once, then the same teardown. It is
//!   also how an export kept at Detach for a mount still listed is finished.
//!   A helper that outlives its KILL goes to the retained queue, whose one
//!   background thread polls it (no call waits for it).
pub(crate) use super::custody::{ExportBackend, ExportGuard, ExportKept, ExportLeaving, Exported};
use super::{
    super::{
        kernel::{Kernel, MountPoint},
        registry::{bound_mut, idle},
        Failure, Service, Success,
    },
    helper::{listed, mounted_under, Helpers, Ran},
};
use layerfs_nfs::{ExportConfig, Released, Server};
use layerfs_overlay::{CleanupState, KernelMount};
use layerfs_protocol::daemon::{
    AbortDisposition, Activity, ControlCode, DetachDisposition, ForceUnmounted, ForcedCleanup,
    ForcedFacts, ForcedOutcome, MountPhase, MountReceipt, MountStatus, MountWork, ReadyMount,
    Reply, TeardownStage, WorkspaceToken, MOUNT_DIRECTORY_LIMIT,
};
use layerfs_store_service::store::BoundWorkspace;
use std::{
    net::{IpAddr, Ipv4Addr, TcpListener},
    path::PathBuf,
    sync::Arc,
};

pub use super::helper::{Helper, HELPER_WAIT, REAP_WAIT};
use super::mounter::{flush_default, refresh, WINDOW};
pub use super::mounter::{Configured, Mounter};

/// Stale inodes one install refreshes through the mount point at most.
pub const REFRESHED: usize = 4096;
/// `0` turns the post-install refresh off (see [`Service::installed_export`]).
pub const REFRESH: &str = "LAYERFS_NFS_REFRESH";
/// Declared NFS serving inputs, assembled once by the application.
#[derive(Clone, Debug)]
pub struct ExportServingConfig {
    /// Existing daemon-owned directory; each mount is a new child of it.
    pub mounts: PathBuf,
    /// Runtime command identity presented as every inode's owner.
    pub command_uid: u32,
    pub command_gid: u32,
    /// Address each export listens on, port chosen by the system.
    pub listen: IpAddr,
    pub mounter: Mounter,
    /// Refuse creating macOS AppleDouble `._*` names.
    pub refuse_apple_double: bool,
    /// Lookup references one export keeps before collecting.
    pub lookups_held: usize,
    /// How long one client helper may run before it is killed and reported
    /// as unknown. Production value [`HELPER_WAIT`].
    pub helper_wait: std::time::Duration,
    /// The post-KILL window in which the helper's own exit is still observed
    /// synchronously; past it the child goes to the retained queue. Zero
    /// skips the window, so a test reaches the retained path at once with a
    /// bounded wait. Production value [`REAP_WAIT`].
    pub reap_wait: std::time::Duration,
    /// Test hook, `None` in production: a file read line by line in place of
    /// the host's mount table, so a test states which mounts exist without
    /// mounting anything.
    pub mount_table: Option<PathBuf>,
    /// The AppleDouble companions' scratch root: one directory per mounted
    /// namespace below it. The daemon sets its own directory's
    /// `appledouble` (D5): several daemons may share one mount home, and
    /// nothing of one daemon lives in it. [`Self::new`] keeps
    /// `<mounts>/.appledouble` for tests and examples that own their home.
    pub spill_root: PathBuf,
    /// Optional macOS APFSX ASIF CoW backend (`None` keeps loopback NFSv3).
    #[cfg(target_os = "macos")]
    pub(crate) apfs: Option<Arc<super::super::apfs::ApfsCache>>,
}
impl ExportServingConfig {
    pub fn new(mounts: PathBuf, command_uid: u32, command_gid: u32, mounter: Mounter) -> Self {
        Self {
            command_uid,
            command_gid,
            listen: IpAddr::V4(Ipv4Addr::LOCALHOST),
            mounter,
            refuse_apple_double: true,
            lookups_held: layerfs_nfs::kernel::LOOKUPS_HELD,
            helper_wait: HELPER_WAIT,
            reap_wait: REAP_WAIT,
            mount_table: None,
            spill_root: mounts.join(".appledouble"),
            #[cfg(target_os = "macos")]
            apfs: None,
            mounts,
        }
    }

    #[cfg(target_os = "macos")]
    pub fn enable_apfs(&mut self, cache_root: PathBuf, work_root: PathBuf) {
        self.apfs = Some(Arc::new(super::super::apfs::ApfsCache::new(
            cache_root,
            work_root,
            self.helper_wait,
        )));
    }
}
/// Process-wide NFS serving: configuration only; each Attach starts its own
/// export and each terminal operation stops it.
#[derive(Debug)]
pub struct ExportServing {
    config: ExportServingConfig,
    helpers: Arc<Helpers>,
}
impl ExportServing {
    pub fn start(config: ExportServingConfig) -> Self {
        let helpers = Helpers::new(config.helper_wait, config.reap_wait);
        Self { config, helpers }
    }
    pub fn config(&self) -> &ExportServingConfig {
        &self.config
    }
    /// Test and diagnostic accessor: the helper exits the queue's one
    /// background thread has observed since the daemon started (newest last,
    /// at most 64 kept).
    /// Production code reports a retained child inside its own refusal text
    /// instead; nothing in the daemon reads this.
    pub fn reaped_helpers(&self) -> Vec<(u32, String)> {
        self.helpers.reaped()
    }
    /// Whether the host's table still lists this mount. The table comes from
    /// the home the daemon owns, never from the mount itself: see [`listed`].
    /// The folder holding the mount point stands in for the mount home, so
    /// an adopted point is judged the same way as one in the home.
    pub(in crate::workspace) fn is_mounted(&self, directory: &str) -> std::io::Result<bool> {
        let directory = std::path::Path::new(directory);
        let home = directory.parent().unwrap_or(&self.config.mounts);
        let points = mounted_under(home, self.config.mount_table.as_deref())?;
        Ok(listed(&points, home, directory))
    }
    fn companion_spill_dir(&self, token: WorkspaceToken) -> PathBuf {
        self.spill_root().join(token.namespace.to_string())
    }
    /// Every companion's scratch directory lives below this one, in the
    /// daemon's own directory, outside every mount home.
    fn spill_root(&self) -> &std::path::Path {
        &self.config.spill_root
    }
    /// At startup, before any Attach: the companions' scratch directories an
    /// earlier daemon of this directory left belong to exports that are gone,
    /// so they go; one line says so. Nothing under the mount home is touched
    /// (D5): another daemon may share it and serve mounts there. The client
    /// mounts and folders a daemon that ended left are cleared by its
    /// launcher, which recorded them.
    pub fn reclaim(&self) -> Vec<String> {
        let mut out = match std::fs::remove_dir_all(self.spill_root()) {
            Ok(()) => vec![format!(
                "removed leftovers under {}",
                self.spill_root().display()
            )],
            Err(_) => Vec::new(),
        };
        #[cfg(target_os = "macos")]
        if let Some(apfs) = self.config.apfs.as_ref() {
            out.extend(apfs.reclaim_work());
        }
        out
    }
    /// Ejects any pooled APFSX containers or parked clean volumes before daemon exit.
    #[cfg(target_os = "macos")]
    pub(in crate::workspace) fn shutdown_apfs(&self) {
        if let Some(apfs) = self.config.apfs.as_ref() {
            apfs.pool().shutdown();
        }
    }
}
pub(super) fn backend_work(backend: &ExportBackend) -> MountWork {
    match backend {
        ExportBackend::Nfs(server) => work(server),
        #[cfg(target_os = "macos")]
        ExportBackend::Apfs(apfs) => apfs.work(),
    }
}
/// The maintained counters of a serving export.
pub(super) fn work(server: &Server) -> MountWork {
    let held = server.held();
    let served = server.counters().iter().map(|count| count.calls).sum();
    MountWork {
        loops_configured: 1,
        loops_entered: 1,
        loops_exited: u16::from(server.exited()),
        loops_joined: u16::from(server.joined()),
        active: 0,
        retained: u32::try_from(held.retained).unwrap_or(u32::MAX),
        completed: served,
        served,
        inline: 0,
        refused: 0,
        terminal: 0,
        forget_units: held.collected,
    }
}
/// The status block of an export-owning entry.
pub(crate) fn block(kernel: &Kernel) -> Option<MountStatus> {
    Some(match kernel {
        Kernel::Exported(exported) => MountStatus {
            phase: MountPhase::Ready,
            ready: Some(exported.ready.clone()),
            detached: false,
            work: Some(backend_work(&exported.backend)),
        },
        Kernel::ExportLeaving(leaving) => MountStatus {
            phase: leaving.phase,
            ready: Some(leaving.ready.clone()),
            detached: leaving.phase == MountPhase::Draining,
            work: Some(leaving.work),
        },
        Kernel::ExportKept(kept) => MountStatus {
            phase: MountPhase::Retained,
            ready: kept.ready.clone(),
            detached: matches!(kept.stage, TeardownStage::Revoke | TeardownStage::Close),
            work: kept.work,
        },
        _ => return None,
    })
}
pub(in crate::workspace) fn receipt(
    token: WorkspaceToken,
    directory: String,
    mount: KernelMount,
    port: u16,
) -> ReadyMount {
    ReadyMount {
        token,
        directory,
        receipt: MountReceipt {
            mount: mount.owner_id(),
            root: mount.root_serial(),
            mount_id: u64::from(port),
            device_major: 0,
            device_minor: 0,
            abi_major: 0,
            abi_minor: 0,
            offered: 0,
            selected: 0,
            max_write: WINDOW,
            max_readahead: WINDOW,
            max_background: 0,
            congestion_threshold: 0,
            page_size: 4096,
            loops: 1,
            abort_bound: true,
        },
    }
}
pub(in crate::workspace) fn kernel_failure(
    code: ControlCode,
    phase: &'static str,
    detail: impl Into<String>,
) -> Failure {
    Failure::Kernel(Box::new(super::super::receipts::KernelFailure {
        code,
        phase,
        detail: detail.into(),
        evidence: None,
    }))
}
/// Where a failed export Attach leaves the entry.
pub(in crate::workspace) enum Stop {
    Unattached(Failure),
    Unknown(Failure),
    Retained(Box<ExportKept>),
}
impl Service {
    /// Attach over NFS: Ready is acknowledged only after the export serves
    /// and the host client's mount helper reported the mount.
    pub(crate) fn attach_export(
        &self,
        serving: &ExportServing,
        token: WorkspaceToken,
        (name, target): (Option<&str>, Option<&str>),
    ) -> Result<Success, Failure> {
        let workspace = self.admit_export(token)?;
        self.guard_custody(token, || {
            #[cfg(feature = "daemon-fault")]
            crate::workspace::fault::hit(crate::workspace::fault::FaultPoint::AttachMount);
            match self.export_admitted(serving, (token, name, target), &workspace) {
                Ok(exported) => {
                    let reply = Reply::Ready(Box::new(exported.ready.clone()));
                    self.settle(token, Kernel::Exported(Box::new(exported)), Activity::Idle);
                    Ok(Success::reply(reply))
                }
                Err(Stop::Unattached(failure)) => {
                    self.settle(token, Kernel::Unattached, Activity::Idle);
                    Err(failure)
                }
                Err(Stop::Unknown(failure)) => {
                    self.settle(token, Kernel::Attaching, Activity::Uncertain);
                    Err(failure)
                }
                Err(Stop::Retained(kept)) => {
                    let custody = kept.custody(token);
                    self.settle(token, Kernel::ExportKept(kept), Activity::Uncertain);
                    Err(Failure::Retained(Box::new(custody)))
                }
            }
        })
    }
    fn admit_export(&self, token: WorkspaceToken) -> Result<Arc<BoundWorkspace>, Failure> {
        let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        let value = bound_mut(&mut entries, token)?;
        if let Kernel::ExportKept(kept) = &value.kernel {
            return Err(Failure::Retained(Box::new(kept.custody(token))));
        }
        idle(value)?;
        if !matches!(value.kernel, Kernel::Unattached) {
            return Err(kernel_failure(
                ControlCode::Invalid,
                "attach:admission",
                "Workspace already owns a kernel connection",
            ));
        }
        value.kernel = Kernel::Attaching;
        value.enter(Activity::Attaching);
        value.epoch = value.epoch.saturating_add(1);
        Ok(value.workspace.clone())
    }
    fn export_admitted(
        &self,
        serving: &ExportServing,
        (token, name, target): (WorkspaceToken, Option<&str>, Option<&str>),
        workspace: &Arc<BoundWorkspace>,
    ) -> Result<Exported, Stop> {
        // Large unseen multi-directory roots go over NFSv3 and are primed (`apfs::prime`).
        #[cfg(target_os = "macos")]
        let (primed, cached_root) = match serving.config.apfs.as_ref() {
            Some(apfs) => {
                match self.try_attach_apfs(serving, apfs, (token, name, target), workspace)? {
                    super::super::apfs::service::ApfsAttach::Exported(e) => return Ok(e),
                    super::super::apfs::service::ApfsAttach::ColdNfs(p, s) => {
                        (p.map(|(k, l)| (apfs, k, l)), Some(s))
                    }
                }
            }
            None => (None, None),
        };
        let config = &serving.config;
        let point = MountPoint::select(&config.mounts, &self.targets, (token, name, target))
            .map_err(Stop::Unattached)?;
        let (directory, adopted) = (point.path, point.adopted);
        self.hold_target(token, point.reserved)
            .map_err(Stop::Unattached)?;
        // An adopted point is neither created nor removed here.
        let remove = |directory: &std::path::Path| {
            if !adopted {
                drop(std::fs::remove_dir(directory));
            }
        };
        let Some(text) = directory
            .to_str()
            .filter(|text| text.len() <= MOUNT_DIRECTORY_LIMIT)
            .map(str::to_owned)
        else {
            return Err(Stop::Unattached(kernel_failure(
                ControlCode::Invalid,
                "attach:directory",
                "mount directory exceeds the control record bound",
            )));
        };
        let unknown = |failure: Failure| {
            if failure.uncertain() {
                Stop::Unknown(failure)
            } else {
                Stop::Unattached(failure)
            }
        };
        // The same preparation as the FUSE Attach: the root serial, then the
        // initial authoritative serial range before any request can create.
        let operation = workspace
            .operation()
            .map_err(|error| Stop::Unattached(Failure::Workspace(error)))?;
        #[cfg(not(target_os = "macos"))]
        let cached_root: Option<u64> = None;
        let root = cached_root
            .map_or_else(
                || {
                    operation
                        .workspace()
                        .base()
                        .map(|b| b.root().root_inode().serial())
                },
                Ok,
            )
            .map_err(|error| Stop::Unattached(Failure::Workspace(error)))?;
        if let Err(error) = operation.workspace().prepare_serials(operation.ports()) {
            let failure = match operation.ports().failure() {
                Ok(Some(cause)) => match cause.as_ref() {
                    crate::store::PortError::History(error) => Failure::History(error.clone()),
                    _ => Failure::Workspace(error),
                },
                Ok(None) | Err(_) => Failure::Workspace(error),
            };
            return Err(unknown(failure));
        }
        drop(operation);
        if let Err(error) = (!adopted)
            .then(|| std::fs::create_dir(&directory))
            .transpose()
        {
            return Err(Stop::Unattached(kernel_failure(
                ControlCode::Failed,
                "attach:directory",
                format!("mount directory {text}: {error}"),
            )));
        }
        let mount = match self.job(workspace.route(), |client: &crate::OwnerClient, route| {
            client.kernel_mount(route, root)
        }) {
            Ok(mount) => mount,
            Err(failure) => {
                remove(&directory);
                return Err(unknown(failure));
            }
        };
        let export = ExportConfig {
            refuse_apple_double: config.refuse_apple_double,
            lookups_held: config.lookups_held,
            companion_spill_dir: Some(serving.companion_spill_dir(token)),
            #[cfg(target_os = "macos")]
            fileid_offset: primed.map_or(0, |_| super::super::apfs::synth::APFS_INO_OFFSET),
            ..ExportConfig::writable(config.command_uid, config.command_gid)
        };
        let started = TcpListener::bind((config.listen, 0)).and_then(|listener| {
            Server::start(
                listener,
                Arc::new(crate::Mounted(workspace.clone())),
                mount,
                export,
            )
        });
        let server = match started {
            Ok(server) => server,
            Err(error) => {
                remove(&directory);
                return Err(self.unwind_export(
                    workspace,
                    mount,
                    None,
                    kernel_failure(ControlCode::Failed, "attach:export", error.to_string()),
                ));
            }
        };
        let port = server.local_addr().port();
        match serving.helpers.run(
            &config.mounter.mount,
            !config.mounter.configured.mount,
            port,
            &text,
        ) {
            Ran::Done => {}
            Ran::Interrupted(detail, _) => {
                // The mount helper may have reached the kernel before its
                // deadline. Keep the export alive and do not revoke/delete
                // through a possibly mounted directory.
                return Err(Stop::Retained(Box::new(ExportKept {
                    ready: None,
                    stage: TeardownStage::Detach,
                    detail,
                    work: Some(work(&server)),
                    exported: Some(Box::new(Exported {
                        backend: ExportBackend::Nfs(Arc::new(server)),
                        mount,
                        ready: receipt(token, text, mount, port),
                        tracked: false,
                        adopted,
                    })),
                    evidence: Box::new(()),
                    forced: None,
                })));
            }
            Ran::Busy(detail) | Ran::Failed(detail) => {
                let released = server.stop();
                remove(&directory);
                drop(std::fs::remove_dir(serving.spill_root()));
                return Err(self.unwind_export(
                    workspace,
                    mount,
                    Some(released),
                    kernel_failure(ControlCode::Failed, "attach:mount", detail),
                ));
            }
        }
        #[cfg(target_os = "macos")]
        if let Some((apfs, key, base_logical)) = primed {
            apfs.prime(workspace.clone(), key, base_logical);
        }
        Ok(Exported {
            backend: ExportBackend::Nfs(Arc::new(server)),
            mount,
            ready: receipt(token, text.clone(), mount, port),
            tracked: serving.is_mounted(&text).unwrap_or(false),
            adopted,
        })
    }
    /// No client mount and no export of this attempt remains: revoke its
    /// engine mount so the entry returns to Unattached.
    pub(in crate::workspace) fn unwind_export(
        &self,
        workspace: &BoundWorkspace,
        mount: KernelMount,
        released: Option<Released>,
        failure: Failure,
    ) -> Stop {
        match self.job(workspace.route(), |client: &crate::OwnerClient, route| {
            client.kernel_revoke(route, mount)
        }) {
            Ok(()) => Stop::Unattached(failure),
            Err(revoke) => Stop::Retained(Box::new(ExportKept {
                ready: None,
                stage: TeardownStage::Revoke,
                detail: revoke.wire().detail,
                work: None,
                exported: None,
                evidence: Box::new((failure, mount, released, revoke)),
                forced: None,
            })),
        }
    }
    /// Before a Commit: the client writes back what it buffered, and the
    /// export closes its implicit file descriptors. Runs outside the
    /// registry lock; a Workspace without an export has nothing to flush.
    pub(crate) fn flush_export(&self, token: WorkspaceToken) -> Result<(), Failure> {
        let (backend, workspace, directory) = {
            let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
            let value = super::super::registry::bound(&entries, token)?;
            match &value.kernel {
                Kernel::Exported(exported) => (
                    match &exported.backend {
                        ExportBackend::Nfs(s) => ExportBackend::Nfs(s.clone()),
                        #[cfg(target_os = "macos")]
                        ExportBackend::Apfs(a) => ExportBackend::Apfs(a.clone()),
                    },
                    value.workspace.clone(),
                    exported.ready.directory.clone(),
                ),
                _ => return Ok(()),
            }
        };
        #[cfg(target_os = "macos")]
        if let ExportBackend::Apfs(_) = backend {
            let _ = workspace;
            return Ok(());
        }
        let _ = workspace;
        let ExportBackend::Nfs(server) = backend else {
            unreachable!()
        };
        let Some(serving) = self.export.as_ref() else {
            return Ok(());
        };
        match &serving.config.mounter.flush {
            None => {
                if let Err(detail) = flush_default(std::path::Path::new(&directory)) {
                    return Err(kernel_failure(ControlCode::Failed, "commit:flush", detail));
                }
            }
            Some(helper) => {
                // A flush helper always runs as its process: only mount and
                // unmount have an in-process form.
                match serving
                    .helpers
                    .run(helper, false, server.local_addr().port(), &directory)
                {
                    Ran::Done => {}
                    Ran::Busy(detail) | Ran::Failed(detail) | Ran::Interrupted(detail, _) => {
                        return Err(kernel_failure(ControlCode::Failed, "commit:flush", detail))
                    }
                }
            }
        }
        server.close_files().map_err(|failure| {
            kernel_failure(ControlCode::Failed, "commit:flush", failure.to_string())
        })?;
        Ok(())
    }
    /// After a Commit installed another root: the export's descriptors of the
    /// replaced tree are closed, and the inodes the install made stale that
    /// the client may cache are refreshed through the mount point (see
    /// `layerfs_nfs::kernel::refresh`): a mode-preserving chmod of each, at most
    /// [`REFRESHED`], on a thread of its own after this returns, so the
    /// Commit reply never waits on the client. Best effort: a walk that stops
    /// at the bound, a chmod that fails or one the client never sends leaves
    /// the rest to the client's own revalidation. False without an export.
    pub(crate) fn installed_export(
        &self,
        token: WorkspaceToken,
        workspace: &BoundWorkspace,
        shown: layerfs_content::ObjectId,
        installed: layerfs_content::ObjectId,
    ) -> Result<bool, Failure> {
        let (backend, directory) = {
            let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
            match &super::super::registry::bound(&entries, token)?.kernel {
                Kernel::Exported(exported) => (
                    match &exported.backend {
                        ExportBackend::Nfs(s) => ExportBackend::Nfs(s.clone()),
                        #[cfg(target_os = "macos")]
                        ExportBackend::Apfs(a) => ExportBackend::Apfs(a.clone()),
                    },
                    exported.ready.directory.clone(),
                ),
                _ => return Ok(false),
            }
        };
        #[cfg(target_os = "macos")]
        if let ExportBackend::Apfs(apfs) = backend {
            apfs.apply_installed(workspace, shown, installed)
                .map_err(|detail| {
                    kernel_failure(ControlCode::Failed, "commit:invalidate", detail)
                })?;
            return Ok(true);
        }
        let ExportBackend::Nfs(server) = backend else {
            unreachable!()
        };
        server.installed().map_err(|failure| {
            kernel_failure(
                ControlCode::Failed,
                "commit:invalidate",
                failure.to_string(),
            )
        })?;
        // `LAYERFS_NFS_REFRESH=0` leaves the client to its own revalidation
        // (`actimeo`, close-to-open): the comparison without the refresh.
        if std::env::var(REFRESH).is_ok_and(|value| value == "0") {
            return Ok(true);
        }
        let mut stale = std::collections::BTreeSet::new();
        // A walk that stops (at the bound, or failing) refreshes what it found;
        // the rest is revalidated on the client's own schedule.
        let _ = workspace.stale_after_install(shown, installed, |found| {
            stale.insert(match found {
                crate::store::Stale::Inode(serial) => serial,
                crate::store::Stale::Entry { parent, .. } => parent,
            });
            if stale.len() >= REFRESHED {
                return Err(std::io::Error::other("refresh bound"));
            }
            Ok(())
        });
        let paths = server.refresh(stale);
        if !paths.is_empty() {
            let root = PathBuf::from(directory);
            let refresher = server.refresher();
            let _ = std::thread::Builder::new()
                .name("layerfs-nfs-refresh".into())
                .spawn(move || refresh(&root, &refresher, &paths));
        }
        Ok(true)
    }
    fn detach_helper(
        &self,
        exported: &Exported,
        pick: fn(&Mounter) -> (&Helper, bool),
    ) -> (Option<Helper>, Ran) {
        let picked = self.export.as_ref().map(|s| {
            let (helper, in_process) = pick(&s.config.mounter);
            (helper.clone(), in_process)
        });
        let port = match &exported.backend {
            ExportBackend::Nfs(server) => server.local_addr().port(),
            #[cfg(target_os = "macos")]
            ExportBackend::Apfs(_) => unreachable!("detach_helper called on apfs"),
        };
        let ran = match &picked {
            Some((helper, in_process)) => self.export.as_ref().unwrap().helpers.run(
                helper,
                *in_process,
                port,
                &exported.ready.directory,
            ),
            None => Ran::Failed("export serving not assembled".into()),
        };
        (picked.map(|(helper, _)| helper), ran)
    }
    /// Normal terminal unmount of an export-owning entry, admitted by
    /// [`take`] (caller holds [`CustodyGuard`]). A busy client mount is the reversible answer.
    pub(crate) fn unmount_export(
        &self,
        token: WorkspaceToken,
        workspace: Arc<BoundWorkspace>,
        mut export_guard: ExportGuard<'_>,
        prior: Activity,
        discard: bool,
    ) -> Result<Success, Failure> {
        #[cfg(target_os = "macos")]
        if matches!(export_guard.exported().backend, ExportBackend::Apfs(_)) {
            return self.unmount_apfs(token, workspace, export_guard, prior, discard);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = discard;
        let (helper, ran) = self.detach_helper(export_guard.exported(), |m| {
            (&m.unmount, !m.configured.unmount)
        });
        match ran {
            Ran::Done => {}
            Ran::Busy(detail) => {
                let exported = export_guard.disarm();
                self.settle(token, Kernel::Exported(Box::new(exported)), prior);
                return Err(kernel_failure(
                    ControlCode::Busy,
                    "unmount:kernel",
                    format!("client reported the mount busy; no terminal effect: {detail}"),
                ));
            }
            Ran::Failed(_) | Ran::Interrupted(..)
                if self.detached_export(export_guard.exported(), helper.as_ref(), &ran) => {}
            Ran::Failed(detail) | Ran::Interrupted(detail, _) => {
                let exported = export_guard.disarm();
                return Err(self.keep_export(
                    token,
                    TeardownStage::Detach,
                    format!("client unmount: {detail}"),
                    exported,
                    None,
                ));
            }
        }
        let exported = export_guard.disarm();
        self.teardown_export(token, &workspace, exported, None)?;
        self.close(token, &workspace, None, None, true)
    }
    /// Whether a failed or timed-out helper proves the client mount is gone:
    /// Attach saw the mount listed (`tracked`), the helper cannot detach
    /// lazily, the helper has ended, and the host's table does not list it
    /// now. A lazy detach (`umount -l`, the Linux force helper) removes the
    /// table entry while the kernel still holds the superblock, so it is
    /// never proof. Neither is a plain Linux `umount` still running: it drops
    /// the table entry before the superblock's shutdown, which flushes the
    /// client's writes through this export ([`Ran::ended`]).
    fn detached_export(&self, exported: &Exported, helper: Option<&Helper>, ran: &Ran) -> bool {
        !helper.is_some_and(Helper::lazy)
            && ran.ended()
            && exported.tracked
            && (self.export.as_ref())
                .is_some_and(|s| matches!(s.is_mounted(&exported.ready.directory), Ok(false)))
    }
    /// After the client mount is gone: stop the export, revoke the engine
    /// mount, remove the directory and leave the entry Unattached for Close.
    fn teardown_export(
        &self,
        token: WorkspaceToken,
        workspace: &BoundWorkspace,
        exported: Exported,
        forced: Option<ForcedFacts>,
    ) -> Result<MountWork, Failure> {
        self.export_phase(
            token,
            MountPhase::Draining,
            Some(backend_work(&exported.backend)),
        );
        let Exported {
            backend,
            mount,
            ready,
            tracked,
            adopted,
        } = exported;
        let ExportBackend::Nfs(server) = backend else {
            unreachable!("teardown_export called on non-nfs backend");
        };
        let (released, stopped) = match Arc::try_unwrap(server) {
            Ok(mut server) => {
                let released = server.shutdown();
                super::profile::report(&self.owner, &self.store, &server, &released);
                (released, work(&server))
            }
            Err(server) => {
                return Err(self.keep_export(
                    token,
                    TeardownStage::Requests,
                    "export still shared by a running control step".into(),
                    Exported {
                        backend: ExportBackend::Nfs(server),
                        mount,
                        ready,
                        tracked,
                        adopted,
                    },
                    forced,
                ))
            }
        };
        if let Err(failure) = self.job(workspace.route(), |client: &crate::OwnerClient, route| {
            client.kernel_revoke(route, mount)
        }) {
            return Err(self.settle_kept(
                token,
                ExportKept {
                    ready: Some(ready),
                    stage: TeardownStage::Revoke,
                    detail: failure.wire().detail,
                    work: None,
                    exported: None,
                    evidence: Box::new((failure, mount, released)),
                    forced,
                },
            ));
        }
        if !adopted {
            drop(std::fs::remove_dir(&ready.directory));
        }
        if let Some(serving) = self.export.as_ref() {
            drop(std::fs::remove_dir(serving.spill_root()));
        }
        if let Ok(mut entries) = self.entries.lock() {
            if let Ok(binding) = bound_mut(&mut entries, token) {
                binding.kernel = Kernel::Unattached;
                binding.target = None;
            }
        }
        self.released
            .lock()
            .map(|mut last| *last = Some((token, released)))
            .ok();
        Ok(stopped)
    }
    pub(in crate::workspace) fn export_phase(
        &self,
        token: WorkspaceToken,
        phase: MountPhase,
        work: Option<MountWork>,
    ) {
        if let Ok(mut entries) = self.entries.lock() {
            if let Ok(binding) = bound_mut(&mut entries, token) {
                if let Kernel::ExportLeaving(leaving) = &mut binding.kernel {
                    leaving.phase = phase;
                    if let Some(work) = work {
                        leaving.work = work;
                    }
                }
            }
        }
    }
    /// Describes retained export custody for an operator. Observation only.
    pub fn retained_export(&self, token: WorkspaceToken) -> Result<Option<String>, Failure> {
        if let Some(serving) = &self.export {
            serving.helpers.reap();
        }
        let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        Ok(match &bound_mut(&mut entries, token)?.kernel {
            Kernel::ExportKept(kept) => Some(format!("{kept:?}")),
            _ => None,
        })
    }
    /// Forced terminal unmount of an export-owning entry: the same
    /// before-effect guard as FUSE, one forced client unmount, then the
    /// normal teardown and Close.
    pub(crate) fn force_export(
        &self,
        token: WorkspaceToken,
        relinquish_unknown: bool,
    ) -> Result<Success, Failure> {
        if let Some(workspace) = self.admit_unattached(token)? {
            return self.guard_custody(token, || self.close(token, &workspace, None, None, false));
        }
        let (workspace, exported, commit, prior) = {
            let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
            let value = bound_mut(&mut entries, token)?;
            // Read before `take` drops the retained custody: a restartable
            // prior's Commit custody and fence must reach this attempt's
            // receipt, and `take` consumes the only copy (#538).
            let (commit, prior) =
                super::super::teardown::forced::guard(value, token, relinquish_unknown)?;
            let exported = take(&mut value.kernel, MountPhase::Stopping)?;
            value.enter(Activity::Closing);
            value.epoch = value.epoch.saturating_add(1);
            (value.workspace.clone(), exported, commit, prior)
        };
        self.guard_custody(token, || {
            let mut facts = ForcedFacts {
                abort: AbortDisposition::Written,
                detach: DetachDisposition::NotAttempted,
                commit: prior.as_ref().map_or(commit, |facts| facts.commit.clone()),
                fenced: prior.as_ref().map_or(0, |facts| facts.fenced),
            };
            let panic_facts = ForcedFacts {
                detach: DetachDisposition::Failed,
                ..facts.clone()
            };
            let mut export_guard = ExportGuard::new(self, token, exported, Some(panic_facts));
            #[cfg(target_os = "macos")]
            if matches!(export_guard.exported().backend, ExportBackend::Apfs(_)) {
                return self.force_apfs(token, workspace, export_guard, facts);
            }
            let (helper, ran) =
                self.detach_helper(export_guard.exported(), |m| (&m.force, !m.configured.force));
            match ran {
                Ran::Done => {}
                Ran::Busy(_) | Ran::Failed(_) | Ran::Interrupted(..)
                    if self.detached_export(export_guard.exported(), helper.as_ref(), &ran) => {}
                other => {
                    let (detach, detail) = match other {
                        Ran::Busy(detail) => (DetachDisposition::Busy, detail),
                        Ran::Failed(detail) | Ran::Interrupted(detail, _) => {
                            (DetachDisposition::Failed, detail)
                        }
                        Ran::Done => unreachable!(),
                    };
                    facts.detach = detach;
                    let exported = export_guard.disarm();
                    return Err(self.keep_export(
                        token,
                        TeardownStage::Detach,
                        format!("forced client unmount: {detail}"),
                        exported,
                        Some(facts),
                    ));
                }
            }
            facts.detach = DetachDisposition::Detached;
            let exported = export_guard.disarm();
            let work = self.teardown_export(token, &workspace, exported, Some(facts.clone()))?;
            let kernel = self.closed(token, &workspace, None, Some(facts.clone()), true)?;
            let (cleanup, observation_failure) = match self
                .owner
                .observe_cleanup(None, token.namespace, token.workspace.to_bytes())
                .map_err(Failure::Owner)
            {
                Ok(CleanupState::Held) => (ForcedCleanup::Held, None),
                Ok(CleanupState::Queued) => (ForcedCleanup::Queued, None),
                Ok(CleanupState::Gone) => (ForcedCleanup::Gone, None),
                Ok(CleanupState::Live) => (
                    ForcedCleanup::Unobserved,
                    Some(Box::new(Failure::Rejected(
                        ControlCode::Unknown,
                        "closed Workspace remains live",
                    ))),
                ),
                Err(error) => (ForcedCleanup::Unobserved, Some(Box::new(error))),
            };
            self.depart(
                token,
                Success {
                    reply: Reply::ForceUnmounted(Box::new(ForceUnmounted {
                        token,
                        outcome: ForcedOutcome {
                            facts,
                            work,
                            cleanup,
                        },
                    })),
                    commit: None,
                    observation_failure,
                    kernel,
                },
                true,
            )
        })
    }
}
/// Terminal admission over an export-owning entry; the entry observes the
/// export as leaving until the operation settles it.
pub(crate) fn take(kernel: &mut Kernel, phase: MountPhase) -> Result<Exported, Failure> {
    let exported = match kernel {
        Kernel::Exported(_) => match std::mem::replace(kernel, Kernel::Unattached) {
            Kernel::Exported(exported) => *exported,
            _ => unreachable!("checked export"),
        },
        Kernel::ExportKept(kept)
            if phase == MountPhase::Stopping && (kept.forceable() || kept.restartable()) =>
        {
            match std::mem::replace(kernel, Kernel::Unattached) {
                Kernel::ExportKept(mut kept) => *kept.exported.take().expect("retained export"),
                _ => unreachable!("checked retained export"),
            }
        }
        Kernel::ExportLeaving(_) => {
            return Err(kernel_failure(
                ControlCode::Busy,
                "unmount:admission",
                "terminal unmount already admitted",
            ))
        }
        _ => {
            return Err(kernel_failure(
                ControlCode::Invalid,
                "unmount:admission",
                "Workspace owns no export",
            ))
        }
    };
    *kernel = Kernel::ExportLeaving(Box::new(ExportLeaving {
        ready: exported.ready.clone(),
        phase,
        work: backend_work(&exported.backend),
    }));
    Ok(exported)
}
