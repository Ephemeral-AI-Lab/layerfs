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
//! - Ready carries the same receipt record; an NFS receipt names the `Nfs`
//!   route, and its `mount_id` is the export's TCP port.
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
        kernel::Kernel, registry::bound_mut, route::attach::Stop, teardown::forced::STILL_MOUNTED,
        Failure, Service, Success,
    },
    helper::{export_path, listed, mounted_under, Address, Helpers, Ran},
};
use crate::workspace::registry::{Detach, Work};
use layerfs_nfs::{ExportConfig, Server};
use layerfs_overlay::KernelMount;
use layerfs_protocol::daemon::{
    AbortDisposition, CommitKnowledge, ControlCode, MountReceipt, MountStatus, ReadyMount,
    WorkspaceToken,
};
use layerfs_protocol::provision::daemon_setup::KernelRoute;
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
/// Only a confirmed detach starts shutdown. The accept thread may still be waking.
pub(crate) fn block(exported: &Exported) -> MountStatus {
    let draining = exported.server.stopping();
    MountStatus {
        mounted: !draining,
        ready: Some(exported.ready.clone()),
        detached: draining,
    }
}
fn receipt(token: WorkspaceToken, directory: String, mount: KernelMount, port: u16) -> ReadyMount {
    ReadyMount {
        token,
        directory,
        receipt: MountReceipt {
            route: KernelRoute::Nfs,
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
impl Service {
    /// Attach over NFS: Ready is acknowledged only after the export serves
    /// and the host client's mount helper reported the mount.
    pub(crate) fn attach_export(
        &self,
        serving: &Arc<ExportServing>,
        token: WorkspaceToken,
        binding: layerfs_history::BranchSnapshot,
        (name, target): (Option<&str>, Option<&str>),
    ) -> Result<Success, Failure> {
        self.attach_kernel(token, binding, false, |workspace| {
            self.export_admitted(serving, (token, name, target), workspace)
        })
    }
    fn export_admitted(
        &self,
        serving: &Arc<ExportServing>,
        (token, name, target): (WorkspaceToken, Option<&str>, Option<&str>),
        workspace: &Arc<BoundWorkspace>,
    ) -> Result<(Kernel, ReadyMount), Stop> {
        let config = &serving.config;
        let (point, mount) =
            self.prepare_mount(workspace, &config.mounts, (token, name, target), false)?;
        let directory = point.directory;
        let adopted = point.adopted;
        let remove = || {
            if !adopted {
                drop(std::fs::remove_dir(&directory));
            }
        };
        // A call that panics fences the export; revoking the publication
        // wakes a Commit parked behind a ticket that call retained.
        let fenced = Arc::downgrade(workspace);
        let started = export_path().and_then(|path| {
            let services = crate::Mounted(workspace.clone());
            #[cfg(feature = "daemon-fault")]
            let services = crate::workspace::fault::Export(services);
            Server::start(
                TcpListener::bind((config.listen, 0))?,
                Arc::new(services),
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
                remove();
                return Err(self.unwind_export(
                    workspace,
                    mount,
                    Failure::kernel(ControlCode::Failed, "attach:export", error.to_string()),
                ));
            }
        };
        let port = server.local_addr().port();
        let mut exported = Exported {
            serving: serving.clone(),
            server,
            mount,
            ready: receipt(token, directory.clone(), mount, port),
            tracked: None,
            adopted,
        };
        let directory_text = &exported.ready.directory;
        let address = Address::of(&exported.server);
        match serving
            .helpers
            .run(&config.mounter.mount, &address, directory_text)
        {
            Ran::Done => {
                exported.tracked = Some(serving.is_mounted(directory_text).unwrap_or(false));
                let ready = exported.ready.clone();
                Ok((Kernel::Exported(Arc::new(exported)), ready))
            }
            Ran::Interrupted(detail, _) => Err(Stop::Broken(
                Kernel::Exported(Arc::new(exported)),
                Failure::kernel(ControlCode::Unknown, "attach:mount", detail),
            )),
            Ran::Busy(detail) | Ran::Failed(detail) | Ran::Signaled(detail) => {
                exported.server.stop();
                remove();
                drop(std::fs::remove_dir(serving.spill_root()));
                Err(self.unwind_export(
                    workspace,
                    mount,
                    Failure::kernel(ControlCode::Failed, "attach:mount", detail),
                ))
            }
        }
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
            Err(revoke) => Stop::Broken(
                Kernel::Unattached,
                Failure::kernel(
                    ControlCode::Unknown,
                    "attach:revoke",
                    format!(
                        "{}; then the engine mount's revoke failed: {}",
                        failure.wire().detail,
                        revoke.wire().detail
                    ),
                ),
            ),
        }
    }
    /// After a Commit installed another root: the export's descriptors of the
    /// replaced tree are closed, and the inodes the install made stale that
    /// the client may cache are refreshed through the mount point (see
    /// `layerfs_nfs::kernel::refresh`): a mode-preserving chmod of each, at most
    /// [`REFRESHED`], on a thread of its own after this returns, so the
    /// Commit reply never waits on the client. Best effort: the bound, a chmod
    /// that fails or one the client never sends leaves the rest to the client's
    /// own revalidation. False without an export.
    pub(crate) fn installed_export(
        &self,
        token: WorkspaceToken,
        workspace: &BoundWorkspace,
        shown: layerfs_content::ObjectId,
        installed: layerfs_content::ObjectId,
    ) -> Result<bool, Failure> {
        let Some(exported) = self.export_for(token, false)? else {
            return Ok(false);
        };
        let server = &exported.server;
        server.installed().map_err(|failure| {
            Failure::kernel(
                ControlCode::Failed,
                "commit:invalidate",
                failure.to_string(),
            )
        })?;
        // `LAYERFS_NFS_REFRESH=0` leaves the client to its own revalidation
        // (`actimeo`, close-to-open): the comparison without the refresh.
        let refreshes =
            std::env::var(REFRESH).map_or(
                REFRESHED,
                |value| {
                    if value == "0" {
                        0
                    } else {
                        REFRESHED
                    }
                },
            );
        let mut stale = std::collections::BTreeSet::new();
        // What the bound leaves out is revalidated on the client's own schedule.
        let visit = |found: &crate::store::Stale<'_>| {
            if stale.len() < refreshes {
                stale.insert(match found {
                    crate::store::Stale::Inode(serial) | crate::store::Stale::Removed(serial) => {
                        *serial
                    }
                    crate::store::Stale::Entry { parent, .. } => *parent,
                });
            }
            Ok(())
        };
        // The client is right without it: no change is named then, until its name
        // is looked up again.
        if let Err(failure) = self.follow_install(workspace, shown, installed, visit) {
            (self.job(workspace.route(), |client, route| {
                client.forget_places(route)
            }))
            .map_err(|_| failure)?;
        }
        let paths = server.refresh(stale);
        if !paths.is_empty() {
            let root = PathBuf::from(&exported.ready.directory);
            let refresher = server.refresher();
            let _ = std::thread::Builder::new()
                .name("layerfs-nfs-refresh".into())
                .spawn(move || refresh(&root, &refresher, &paths));
        }
        Ok(true)
    }
}

impl Exported {
    /// A zero exit still needs a mount-table check. A failed helper can
    /// establish detach only if Attach saw this mount and the non-lazy
    /// helper has ended. A running or lazy Linux unmount can drop the
    /// table entry while the superblock is still flushing writes.
    fn detach_helper(&self) -> Ran {
        let serving = &self.serving;
        let helper = &serving.config.mounter.force;
        let directory = &self.ready.directory;
        let ran = serving
            .helpers
            .run(helper, &Address::of(&self.server), directory);
        match ran {
            Ran::Done => match serving.is_mounted(directory) {
                Ok(false) => Ran::Done,
                Ok(true) => Ran::Failed("helper exited successfully but still mounted".into()),
                // An unreadable table proves neither detach nor a safe
                // second attempt against the same client mount.
                Err(error) => Ran::Interrupted(format!("cannot verify detach: {error}"), true),
            },
            _ if self.tracked == Some(true)
                && ran.ended()
                && !helper.lazy()
                && matches!(serving.is_mounted(directory), Ok(false)) =>
            {
                Ran::Done
            }
            _ => ran,
        }
    }
}

impl Service {
    /// After the client mount is gone: finish shutdown or reuse its cached result,
    /// revoke the engine mount, remove the directory and leave the entry
    /// Unattached for Close. A failed revoke leaves the stopped export in
    /// the entry and its failure in the retirement.
    fn teardown_export(
        &self,
        token: WorkspaceToken,
        workspace: &BoundWorkspace,
        exported: &Exported,
    ) -> Result<(), Failure> {
        let released = exported.server.shutdown();
        self.revoke_kernel(workspace, exported.mount)?;
        if !exported.adopted {
            drop(std::fs::remove_dir(&exported.ready.directory));
        }
        drop(std::fs::remove_dir(exported.serving.spill_root()));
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
        Ok(())
    }
    /// Forced terminal unmount of an export-owning entry: the same
    /// before-effect guard as FUSE, one forced client unmount, then the
    /// normal teardown and Close. The entry keeps its export throughout; this
    /// works on a clone, so a refusal or an unwind leaves nothing to restore.
    pub(crate) fn force_export(
        &self,
        token: WorkspaceToken,
        inline: bool,
        workspace: Arc<BoundWorkspace>,
        exported: Arc<Exported>,
        commit: CommitKnowledge,
    ) -> Result<Success, Failure> {
        let ran = exported.detach_helper();
        if !matches!(ran, Ran::Done) {
            exported.server.revoke();
            return Err(self.still_mounted(token, commit, ran));
        }
        let abort = AbortDisposition::Written;
        let pending = Success::detached(token, abort, &commit);
        // Bounded here; what is still running is joined by the teardown,
        // on the retirement thread when this one does not wait for it.
        let wait = if inline {
            exported.serving.config.drain_wait
        } else {
            Duration::ZERO
        };
        let drained = exported.server.try_shutdown(wait).is_some();
        self.after_detach(token, inline && drained, pending, move |service| {
            service.teardown_export(token, &workspace, &exported)?;
            service.close_forced(token, &workspace, None, abort, commit)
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
                retired.detach = Detach::Retryable(commit);
            }
            value.enter(Work::Broken { local: false });
            value.epoch = value.epoch.saturating_add(1);
        }
        let code = if retry {
            ControlCode::Failed
        } else {
            ControlCode::Unknown
        };
        Failure::kernel(code, STILL_MOUNTED, detail)
    }
}
