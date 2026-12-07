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
pub(crate) use super::custody::{ExportGuard, ExportKept, ExportLeaving, Exported};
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

/// Largest write and read the export negotiates: FSINFO's `wtmax`/`rtmax`
/// (`layerfs_nfs::TRANSFER_WINDOW`, 256 KiB = one engine write window) and the
/// `rsize`/`wsize` it asks the host client to mount with. One source: the
/// receipt, the mount options and FSINFO cannot drift apart.
const WINDOW: u32 = layerfs_nfs::TRANSFER_WINDOW;
pub use super::helper::{Helper, HELPER_WAIT, REAP_WAIT};

/// Stale inodes one install refreshes through the mount point at most.
pub const REFRESHED: usize = 4096;
/// `0` turns the post-install refresh off (see [`Service::installed_export`]).
pub const REFRESH: &str = "LAYERFS_NFS_REFRESH";

/// One mode-preserving chmod of each path below `root`, through the host's
/// NFS client, in order and at most once each. A symbolic link (chmod would
/// follow it), a path that is gone and a path that now names another inode
/// than its serial are skipped. Each chmod asks the mode the client shows
/// and is marked with exactly that mode first, so the export answers it
/// without a change; a client chmod to another mode is still applied, and
/// stays (see `layerfs_nfs::kernel::refresh`). Stops when the export is gone.
fn refresh(root: &std::path::Path, refresher: &layerfs_nfs::Refresher, paths: &[(u64, PathBuf)]) {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    for (serial, path) in paths {
        let path = root.join(path);
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() || metadata.ino() != *serial {
            continue;
        }
        let mode = metadata.mode() & 0o7777;
        if !refresher.arm(*serial, mode) {
            return;
        }
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode));
    }
}
/// How the host's NFS client mounts, flushes and unmounts an export.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Mounter {
    pub mount: Helper,
    pub unmount: Helper,
    pub force: Helper,
    /// Writes back what the client buffered before a Commit; `sync_volume_np`
    /// of the export directory on macOS (its failure refuses the Commit) or
    /// `sync(2)` elsewhere when absent.
    pub flush: Option<Helper>,
}
impl Mounter {
    /// The host's own client: `mount_nfs` on macOS (no root needed), the
    /// Linux NFS client elsewhere (root, as the daemon is in its container).
    /// The macOS mount is soft (an export that ended fails calls after the
    /// retries instead of hanging them) and hidden from Finder (`nobrowse`).
    /// `dumbtimer,timeo=300` keeps a slow answer from failing as a timeout:
    /// against a loopback server the round-trip estimator settles near its
    /// floor, and a soft call then gave up within seconds. `mutejukebox`
    /// keeps an `NFS3ERR_JUKEBOX` answer from raising the "server not
    /// responding" dialog. A dead export still fails calls (connection
    /// refused), within seconds. `noatime` stops the client from updating the
    /// access time: this export keeps one timestamp and shows it as atime,
    /// mtime and ctime alike, and `layerfs-nfs` decodes and drops a SETATTR's
    /// access time, so the update would cost one SETATTR per file a read or a
    /// scan touches and change nothing.
    pub fn host() -> Self {
        let helper = |words: &[&str]| Helper(words.iter().map(|w| (*w).to_owned()).collect());
        if cfg!(target_os = "macos") {
            // `rsize`/`wsize` ask for the window FSINFO declares; the client
            // clamps to the smaller of the two.
            let options = format!(
                "vers=3,tcp,port={{port}},mountport={{port}},locallocks,nfc,noatime,actimeo=60,rsize={WINDOW},wsize={WINDOW},dsize=131072,readahead=64,soft,intr,dumbtimer,timeo=300,retrans=6,mutejukebox,nobrowse"
            );
            Self {
                mount: helper(&["/sbin/mount_nfs", "-o", &options, "127.0.0.1:/", "{dir}"]),
                unmount: helper(&["/sbin/umount", "{dir}"]),
                force: helper(&["/sbin/umount", "-f", "{dir}"]),
                flush: None,
            }
        } else {
            Self {
                mount: helper(&[
                    "mount",
                    "-t",
                    "nfs",
                    "-o",
                    "vers=3,proto=tcp,port={port},mountport={port},mountproto=tcp,nolock,actimeo=60",
                    "127.0.0.1:/",
                    "{dir}",
                ]),
                unmount: helper(&["umount", "{dir}"]),
                force: helper(&["umount", "-f", "-l", "{dir}"]),
                flush: None,
            }
        }
    }
}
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
            mounts,
        }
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
    fn is_mounted(&self, directory: &str) -> std::io::Result<bool> {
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
        let spill = self.spill_root();
        match std::fs::remove_dir_all(spill) {
            Ok(()) => vec![format!("removed leftovers under {}", spill.display())],
            Err(_) => Vec::new(),
        }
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
            work: Some(work(&exported.server)),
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
fn receipt(token: WorkspaceToken, directory: String, mount: KernelMount, port: u16) -> ReadyMount {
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
fn kernel_failure(code: ControlCode, phase: &'static str, detail: impl Into<String>) -> Failure {
    Failure::Kernel(Box::new(super::super::receipts::KernelFailure {
        code,
        phase,
        detail: detail.into(),
        evidence: None,
    }))
}
/// Where a failed export Attach leaves the entry.
enum Stop {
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
        let root = operation
            .workspace()
            .base()
            .map(|base| base.root().root_inode().serial())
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
        match serving.helpers.run(&config.mounter.mount, port, &text) {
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
                        server: Arc::new(server),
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
        Ok(Exported {
            server: Arc::new(server),
            mount,
            ready: receipt(token, text.clone(), mount, port),
            tracked: serving.is_mounted(&text).unwrap_or(false),
            adopted,
        })
    }
    /// No client mount and no export of this attempt remains: revoke its
    /// engine mount so the entry returns to Unattached.
    fn unwind_export(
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
        let (server, directory) = {
            let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
            match &super::super::registry::bound(&entries, token)?.kernel {
                Kernel::Exported(exported) => {
                    (exported.server.clone(), exported.ready.directory.clone())
                }
                _ => return Ok(()),
            }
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
                match serving
                    .helpers
                    .run(helper, server.local_addr().port(), &directory)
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
        let (server, directory) = {
            let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
            match &super::super::registry::bound(&entries, token)?.kernel {
                Kernel::Exported(exported) => {
                    (exported.server.clone(), exported.ready.directory.clone())
                }
                _ => return Ok(false),
            }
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
        pick: fn(&Mounter) -> &Helper,
    ) -> (Option<Helper>, Ran) {
        let helper = self
            .export
            .as_ref()
            .map(|s| pick(&s.config.mounter).clone());
        let port = exported.server.local_addr().port();
        let ran = match &helper {
            Some(h) => {
                self.export
                    .as_ref()
                    .unwrap()
                    .helpers
                    .run(h, port, &exported.ready.directory)
            }
            None => Ran::Failed("export serving not assembled".into()),
        };
        (helper, ran)
    }
    /// Normal terminal unmount of an export-owning entry, admitted by
    /// [`take`] (caller holds [`CustodyGuard`]). A busy client mount is the reversible answer.
    pub(crate) fn unmount_export(
        &self,
        token: WorkspaceToken,
        workspace: Arc<BoundWorkspace>,
        mut export_guard: ExportGuard<'_>,
        prior: Activity,
    ) -> Result<Success, Failure> {
        let (helper, ran) = self.detach_helper(export_guard.exported(), |m| &m.unmount);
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
        self.export_phase(token, MountPhase::Draining, Some(work(&exported.server)));
        let Exported {
            server,
            mount,
            ready,
            tracked,
            adopted,
        } = exported;
        let (released, stopped) = match Arc::try_unwrap(server) {
            Ok(mut server) => {
                let released = server.shutdown();
                if let Some(report) = server.profile_report() {
                    eprint!("{report}");
                    eprintln!("--- RELEASED ---\n  {released:?}");
                    if let Ok(owner_work) = self.owner.diagnostics() {
                        let sql = owner_work.sql_foreground.total();
                        eprintln!(
                            "--- OVERLAY SQL ---\n  total: attempts={} execs={} rows_ret={} rows_chg={} blob_bytes={} vm_steps={} elapsed_ms={:.2}",
                            sql.attempts,
                            sql.executions,
                            sql.rows_returned,
                            sql.rows_changed,
                            sql.returned_blob_bytes,
                            sql.vm_steps,
                            sql.elapsed_ns as f64 / 1e6
                        );
                        let names = [
                            "Startup", "Begin", "Commit", "Rollback", "Inode", "DirEntry",
                            "Payload", "Frontier", "Capture", "OpRecord", "Explain", "Reclaim",
                        ];
                        for (name, st) in names
                            .iter()
                            .zip(owner_work.sql_foreground.statements.iter())
                        {
                            if st.attempts > 0 {
                                eprintln!(
                                    "    {:<10} attempts={:<8} rows_ret={:<8} rows_chg={:<8} blob_bytes={:<12} elapsed_ms={:.2}",
                                    name, st.attempts, st.rows_returned, st.rows_changed, st.returned_blob_bytes, st.elapsed_ns as f64 / 1e6
                                );
                            }
                        }
                        eprintln!(
                            "--- OVERLAY PAYLOAD ---\n  {:?}",
                            owner_work.payload_foreground
                        );
                    }
                    if let Ok(cache) = self.store.cache_work() {
                        eprintln!("--- STORE CACHE ---\n  {cache:?}");
                    }
                    eprintln!("--- STORE READ ---\n  {:?}", self.store.read_work());
                    for idx in 0..8 {
                        if let Some(st_diag) = self.store.reader_storage_diagnostics(idx) {
                            eprintln!("--- STORAGE READER {idx} ---\n  {st_diag:?}");
                        }
                    }
                    eprintln!("=== END LAYERFS_NFS_PROFILE ===");
                }
                (released, work(&server))
            }
            Err(server) => {
                return Err(self.keep_export(
                    token,
                    TeardownStage::Requests,
                    "export still shared by a running control step".into(),
                    Exported {
                        server,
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
    fn export_phase(&self, token: WorkspaceToken, phase: MountPhase, work: Option<MountWork>) {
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
            let (helper, ran) = self.detach_helper(export_guard.exported(), |m| &m.force);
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
        work: work(&exported.server),
    }));
    Ok(exported)
}

/// The export volume's own flush on macOS. A failed `sync_volume_np` refuses
/// the Commit, as a failed flush helper does: `sync(2)` may return before the
/// writes are flushed, so it cannot stand in for the waited flush.
#[cfg(target_os = "macos")]
fn flush_default(directory: &std::path::Path) -> Result<(), String> {
    layerfs_os::process::sync_volume_wait(directory)
        .map_err(|error| format!("sync_volume_np({}): {error}", directory.display()))
}

#[cfg(not(target_os = "macos"))]
fn flush_default(_directory: &std::path::Path) -> Result<(), String> {
    nix::unistd::sync();
    Ok(())
}
