//! NFS kernel serving: the native route's mount entry, beside FUSE.
//!
//! Each Attach serves the Workspace's engine mount as one loopback NFSv3
//! export (`layerfs-nfs`) on a fresh port and under a fresh random path, which
//! admits its client, then has the host's own NFS client mount it on the
//! Workspace's mount directory with the configured helper (`mount_nfs` on
//! macOS). The registry keeps the export as the entry's kernel half; the
//! Workspace API, its control records and every engine and Store step are the
//! ones the FUSE route uses:
//!
//! - Ready carries the same receipt record; an NFS receipt is recognized by
//!   `abi_major == 0`, and its `mount_id` is the export's TCP port.
//! - Commit first has the client write back what it buffered (the flush
//!   helper, else the export volume's own flush: `sync_volume_np(...,
//!   SYNC_VOLUME_WAIT)` on macOS, `sync(2)` elsewhere) and closes the
//!   export's implicit file descriptors, then runs the unchanged Commit. A Commit that installed
//!   another root closes the export's descriptors again; the client
//!   revalidates attributes on its own schedule (close-to-open, `actimeo`).
//! - Status asks for a Drain to expose client writes. Destructive unmount
//!   asks the forced helper to detach, then stops the export (every connection joined,
//!   every reference and descriptor given back), revokes the engine mount
//!   and runs the one logical Close. The entry keeps its `Kernel::Exported`
//!   until then: a detach that is not established leaves it there, revoked
//!   and serving (every call fails), and answers `unmount:still_mounted`,
//!   as the FUSE route keeps its session.
//!   A successful helper must leave the mount absent from the host table.
//!   A helper that failed or ran out of time is judged by the host's mount
//!   table, never by the mount itself: only a mount Attach saw listed there,
//!   and only an ordinary (not lazy) helper, can be known gone
//!   (`export_helper::listed`, `Helper::lazy`).
//!   A helper that outlives its KILL goes to the retained queue, whose one
//!   background thread polls it (no call waits for it).
//! - A call that panics fences its export (`layerfs_nfs::Server::fenced`):
//!   the Workspace is broken and its publication revoked, and every other
//!   Workspace of the daemon serves on.
pub(crate) use super::custody::Exported;
use super::{
    super::{
        kernel::{Kernel, MountPoint},
        receipts::KernelFailure,
        registry::{bound_mut, idle},
        teardown::forced::STILL_MOUNTED,
        Failure, Service, Success,
    },
    helper::{export_path, listed, mounted_under, Address, Helpers, Ran},
};
use crate::workspace::registry::Work;
use layerfs_nfs::{ExportConfig, Released, Server};
use layerfs_overlay::KernelMount;
use layerfs_protocol::daemon::{
    AbortDisposition, CommitKnowledge, ControlCode, DetachDisposition, ForcedFacts, MountPhase,
    MountReceipt, MountStatus, MountWork, ReadyMount, Reply, WorkspaceToken, MOUNT_DIRECTORY_LIMIT,
};
use layerfs_store_service::store::BoundWorkspace;
use std::{
    net::{IpAddr, Ipv4Addr, TcpListener},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

/// Largest write and read the export negotiates: FSINFO's `wtmax`/`rtmax`
/// (`layerfs_nfs::TRANSFER_WINDOW`, 256 KiB = one engine write window) and the
/// `rsize`/`wsize` it asks the host client to mount with. One source: the
/// receipt, the mount options and FSINFO cannot drift apart.
const WINDOW: u32 = layerfs_nfs::TRANSFER_WINDOW;
pub use super::helper::{Helper, HELPER_WAIT, REAP_WAIT};

/// How long a detached export's unmount waits for its threads before the
/// rest of its teardown moves to the background (`layerfs-retire`).
pub const DRAIN_WAIT: Duration = Duration::from_secs(5);
/// Stale inodes one install refreshes through the mount point at most.
pub const REFRESHED: usize = 4096;
/// `0` turns the post-install refresh off (see [`Service::installed_export`]).
pub const REFRESH: &str = "LAYERFS_NFS_REFRESH";

/// One mode-preserving chmod of each path below `root`, through the host's
/// NFS client, in order and at most once each. A symbolic link (chmod would
/// follow it), a path that is gone and a path whose inode number is not its
/// serial's `fileid` (it names another inode) are skipped. Each chmod asks
/// the mode the client shows and is marked with exactly that mode first, so
/// the export answers it without a change; a client chmod to another mode is
/// still applied, and stays (see `layerfs_nfs::kernel::refresh`). Stops when
/// the export is gone.
fn refresh(root: &std::path::Path, refresher: &layerfs_nfs::Refresher, paths: &[(u64, PathBuf)]) {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    for (serial, path) in paths {
        let path = root.join(path);
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() || Some(metadata.ino()) != refresher.fileid(*serial) {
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
                "vers=3,tcp,port={{port}},mountport={{port}},locallocks,nfc,noatime,actimeo=60,rsize={WINDOW},wsize={WINDOW},soft,intr,dumbtimer,timeo=300,retrans=6,mutejukebox,nobrowse"
            );
            Self {
                mount: helper(&[
                    "/sbin/mount_nfs",
                    "-o",
                    &options,
                    "127.0.0.1:{export}",
                    "{dir}",
                ]),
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
                    "127.0.0.1:{export}",
                    "{dir}",
                ]),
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
    /// Runs the export volume's own flush for a `Drain`
    /// when `mounter.flush` is absent, under `helper_wait`; in the daemon's
    /// own process, with no limit, when this or its program file is absent.
    pub write_back: Option<Helper>,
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
    /// How long a detached unmount waits for the export's threads inline
    /// ([`layerfs_nfs::Server::try_shutdown`]). Production value [`DRAIN_WAIT`].
    pub drain_wait: Duration,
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
            write_back: None,
            refuse_apple_double: true,
            lookups_held: layerfs_nfs::kernel::LOOKUPS_HELD,
            helper_wait: HELPER_WAIT,
            reap_wait: REAP_WAIT,
            drain_wait: DRAIN_WAIT,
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
    pub(super) config: ExportServingConfig,
    pub(super) helpers: Arc<Helpers>,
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
    pub(super) fn is_mounted(&self, directory: &str) -> std::io::Result<bool> {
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
/// The status block of an export-owning entry: Draining once its shutdown,
/// which only a confirmed detach starts, has stopped the accept thread.
pub(crate) fn block(exported: &Exported) -> MountStatus {
    let draining = exported.server.exited();
    MountStatus {
        phase: if draining {
            MountPhase::Draining
        } else {
            MountPhase::Ready
        },
        ready: Some(exported.ready.clone()),
        detached: draining,
        work: Some(work(&exported.server)),
    }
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
pub(super) fn kernel_failure(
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
enum Stop {
    Unattached(Failure),
    Unknown(Failure),
    /// The mount helper was killed at its deadline: the export keeps serving.
    Unsettled(Box<Exported>, Failure),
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
                    self.settle(token, Kernel::Exported(Box::new(exported)), Work::Idle);
                    Ok(Success::reply(reply))
                }
                Err(Stop::Unattached(failure)) => {
                    self.settle(token, Kernel::Unattached, Work::Idle);
                    Err(failure)
                }
                Err(Stop::Unknown(failure)) => {
                    self.settle(token, Kernel::Attaching, Work::Broken { local: false });
                    Err(failure)
                }
                Err(Stop::Unsettled(exported, failure)) => {
                    self.settle(
                        token,
                        Kernel::Exported(exported),
                        Work::Broken { local: false },
                    );
                    Err(failure)
                }
            }
        })
    }
    fn admit_export(&self, token: WorkspaceToken) -> Result<Arc<BoundWorkspace>, Failure> {
        let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        let value = bound_mut(&mut entries, token)?;
        if let Some(cause) = value.broken() {
            return Err(super::super::registry::broken(cause));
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
        value.enter(Work::Mount);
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
        // A call that panics fences the export; revoking the publication
        // wakes a Commit parked behind a ticket that call retained.
        let fenced = Arc::downgrade(workspace);
        let started = export_path().and_then(|path| {
            Server::start(
                TcpListener::bind((config.listen, 0))?,
                Arc::new(crate::Mounted(workspace.clone())),
                mount,
                ExportConfig {
                    refuse_apple_double: config.refuse_apple_double,
                    lookups_held: config.lookups_held,
                    companion_spill_dir: Some(serving.companion_spill_dir(token)),
                    on_fence: Some(Arc::new(move || {
                        if let Some(workspace) = fenced.upgrade() {
                            workspace.revoke_publication();
                        }
                    })),
                    ..ExportConfig::writable(path, config.command_uid, config.command_gid)
                },
            )
        });
        let server = match started {
            Ok(server) => server,
            Err(error) => {
                remove(&directory);
                return Err(self.unwind_export(
                    workspace,
                    mount,
                    kernel_failure(ControlCode::Failed, "attach:export", error.to_string()),
                ));
            }
        };
        let port = server.local_addr().port();
        match (serving.helpers).run(&config.mounter.mount, &Address::of(&server), &text) {
            Ran::Done => {}
            Ran::Interrupted(detail, _) => {
                // The mount helper may have reached the kernel before its
                // deadline. Keep the export alive and do not revoke/delete
                // through a possibly mounted directory.
                return Err(Stop::Unsettled(
                    Box::new(Exported {
                        server: Arc::new(server),
                        mount,
                        ready: receipt(token, text, mount, port),
                        tracked: false,
                        adopted,
                        settled: false,
                    }),
                    kernel_failure(ControlCode::Unknown, "attach:mount", detail),
                ));
            }
            Ran::Busy(detail) | Ran::Failed(detail) | Ran::Signaled(detail) => {
                server.stop();
                remove(&directory);
                drop(std::fs::remove_dir(serving.spill_root()));
                return Err(self.unwind_export(
                    workspace,
                    mount,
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
            settled: true,
        })
    }
    /// No client mount and no export of this attempt remains: revoke its
    /// engine mount so the entry returns to Unattached.
    fn unwind_export(
        &self,
        workspace: &BoundWorkspace,
        mount: KernelMount,
        failure: Failure,
    ) -> Stop {
        match self.revoke_kernel(workspace, mount) {
            Ok(()) => Stop::Unattached(failure),
            Err(revoke) => Stop::Unknown(kernel_failure(
                ControlCode::Unknown,
                "attach:revoke",
                format!(
                    "{}; then the engine mount's revoke failed: {}",
                    failure.wire().detail,
                    revoke.wire().detail
                ),
            )),
        }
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
    /// A zero exit still needs a mount-table check. A failed helper can
    /// establish detach only if Attach saw this mount and the non-lazy
    /// helper has ended. A running or lazy Linux unmount can drop the
    /// table entry while the superblock is still flushing writes.
    fn detach_helper(&self, exported: &Exported) -> Ran {
        let Some(serving) = &self.export else {
            return Ran::Failed("export serving not assembled".into());
        };
        let helper = &serving.config.mounter.force;
        let directory = &exported.ready.directory;
        let ran = serving
            .helpers
            .run(helper, &Address::of(&exported.server), directory);
        match ran {
            Ran::Done => match serving.is_mounted(directory) {
                Ok(false) => Ran::Done,
                Ok(true) => Ran::Failed("helper exited successfully but still mounted".into()),
                // An unreadable table proves neither detach nor a safe
                // second attempt against the same client mount.
                Err(error) => Ran::Interrupted(format!("cannot verify detach: {error}"), true),
            },
            _ if exported.tracked
                && ran.ended()
                && !helper.lazy()
                && matches!(serving.is_mounted(directory), Ok(false)) =>
            {
                Ran::Done
            }
            _ => ran,
        }
    }
    /// After the client mount is gone: stop the export (the threads
    /// `drained` did not join are joined here, however long that takes),
    /// revoke the engine mount, remove the directory and leave the entry
    /// Unattached for Close. A failed revoke leaves the stopped export in
    /// the entry and its failure in the retirement.
    fn teardown_export(
        &self,
        token: WorkspaceToken,
        workspace: &BoundWorkspace,
        exported: Exported,
        drained: Option<Released>,
    ) -> Result<MountWork, Failure> {
        let released = drained.unwrap_or_else(|| exported.server.shutdown());
        let stopped = work(&exported.server);
        self.revoke_kernel(workspace, exported.mount)?;
        if !exported.adopted {
            drop(std::fs::remove_dir(&exported.ready.directory));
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
    /// Forced terminal unmount of an export-owning entry: the same
    /// before-effect guard as FUSE, one forced client unmount, then the
    /// normal teardown and Close. The entry keeps its export throughout; this
    /// works on a clone, so a refusal or an unwind leaves nothing to restore.
    pub(crate) fn force_export(
        &self,
        token: WorkspaceToken,
        inline: bool,
        ticket: u64,
    ) -> Result<Success, Failure> {
        let (workspace, exported, commit) = {
            let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
            let value = bound_mut(&mut entries, token)?;
            let commit = value.check_detach(ticket)?;
            let Kernel::Exported(exported) = &value.kernel else {
                return Err(kernel_failure(
                    ControlCode::Invalid,
                    "unmount:admission",
                    "Workspace owns no export",
                ));
            };
            let exported = (**exported).clone();
            value.revoke().retry = None;
            (value.workspace.clone(), exported, commit)
        };
        self.guard_custody(token, || {
            let ran = self.detach_helper(&exported);
            if !matches!(ran, Ran::Done) {
                return Err(self.still_mounted(token, commit, ran));
            }
            let facts = ForcedFacts {
                abort: AbortDisposition::Written,
                detach: DetachDisposition::Detached,
                commit,
                fenced: 0,
            };
            let pending = Success::detached(token, &facts, work(&exported.server));
            // Bounded here; what is still running is joined by the teardown,
            // on the retirement thread when this one does not wait for it.
            let wait = self
                .export
                .as_ref()
                .map_or(DRAIN_WAIT, |s| s.config.drain_wait);
            let drained = exported.server.try_shutdown(wait);
            self.after_detach(
                token,
                inline && drained.is_some(),
                pending,
                move |service| {
                    let stopped = service.teardown_export(token, &workspace, exported, drained)?;
                    service.close_forced(token, &workspace, None, facts, stopped)
                },
            )
        })
    }
    /// A forced client unmount that did not establish detach: the entry
    /// keeps its export, revoked (every call fails) and broken. Only a helper
    /// that answered with its own exit status may be asked again, by a later
    /// ticket of this generation (#538, #1230); one killed at its deadline or
    /// ended by a signal may still be unmounting, so its outcome is unknown
    /// and it is never resent (#1242).
    fn still_mounted(&self, token: WorkspaceToken, commit: CommitKnowledge, ran: Ran) -> Failure {
        let retry = ran.answered();
        let detail = match ran {
            Ran::Busy(detail)
            | Ran::Failed(detail)
            | Ran::Signaled(detail)
            | Ran::Interrupted(detail, _) => format!("forced client unmount: {detail}"),
            Ran::Done => unreachable!("a detach that was established"),
        };
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(value) = bound_mut(&mut entries, token) {
            if let Some(retired) = value.retirement.as_mut().filter(|_| retry) {
                retired.retry = Some(commit);
            }
            value.enter(Work::Broken { local: false });
            value.epoch = value.epoch.saturating_add(1);
        }
        Failure::Kernel(Box::new(KernelFailure {
            code: if retry {
                ControlCode::Failed
            } else {
                ControlCode::Unknown
            },
            phase: STILL_MOUNTED,
            detail,
            evidence: None,
        }))
    }
}
