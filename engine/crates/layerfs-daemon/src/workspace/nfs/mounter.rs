//! Host NFS client helpers, post-install attribute refresh, and default volume flush.
use super::helper::{Helper, HELPER_WAIT, REAP_WAIT};
use std::{
    net::{IpAddr, Ipv4Addr},
    path::{Path, PathBuf},
};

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
    pub(crate) apfs: Option<std::sync::Arc<super::super::apfs::ApfsCache>>,
    /// Whether default macOS NFS mounts/unmounts use in-process `direct.rs`
    /// (`false` runs `/sbin/mount_nfs` and `/sbin/umount` as helper subprocesses).
    pub nfs_direct: bool,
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
            nfs_direct: true,
            mounts,
        }
    }

    #[cfg(target_os = "macos")]
    pub fn enable_apfs(&mut self, cache_root: PathBuf, work_root: PathBuf) {
        self.apfs = Some(std::sync::Arc::new(super::super::apfs::ApfsCache::new(
            cache_root,
            work_root,
            self.helper_wait,
        )));
    }
}

/// Largest write and read the export negotiates: FSINFO's `wtmax`/`rtmax`
/// (`layerfs_nfs::TRANSFER_WINDOW`, 256 KiB = one engine write window) and the
/// `rsize`/`wsize` it asks the host client to mount with. One source: the
/// receipt, the mount options and FSINFO cannot drift apart.
pub(super) const WINDOW: u32 = layerfs_nfs::TRANSFER_WINDOW;

/// One mode-preserving chmod of each path below `root`, through the host's
/// NFS client, in order and at most once each. A symbolic link (chmod would
/// follow it), a path that is gone and a path whose inode number is not its
/// serial's `fileid` (it names another inode) are skipped. Each chmod asks
/// the mode the client shows and is marked with exactly that mode first, so
/// the export answers it without a change; a client chmod to another mode is
/// still applied, and stays (see `layerfs_nfs::kernel::refresh`). Stops when
/// the export is gone.
pub(super) fn refresh(root: &Path, refresher: &layerfs_nfs::Refresher, paths: &[(u64, PathBuf)]) {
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
    pub unmount: Helper,
    pub force: Helper,
    /// Writes back what the client buffered before a Commit; `sync_volume_np`
    /// of the export directory on macOS (its failure refuses the Commit) or
    /// `sync(2)` elsewhere when absent.
    pub flush: Option<Helper>,
    /// Helpers a `LAYERFS_NFS_*` configuration set. Such a helper runs as its
    /// process even when its words are exactly the host default's.
    pub configured: Configured,
}

/// Which of [`Mounter`]'s helpers came from a configuration rather than from
/// [`Mounter::host`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Configured {
    pub mount: bool,
    pub unmount: bool,
    pub force: bool,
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
                configured: Configured::default(),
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
                configured: Configured::default(),
            }
        }
    }
}

/// The export volume's own flush on macOS. A failed `sync_volume_np` refuses
/// the Commit, as a failed flush helper does: `sync(2)` may return before the
/// writes are flushed, so it cannot stand in for the waited flush.
#[cfg(target_os = "macos")]
pub(super) fn flush_default(directory: &Path) -> Result<(), String> {
    layerfs_os::process::sync_volume_wait(directory)
        .map_err(|error| format!("sync_volume_np({}): {error}", directory.display()))
}

#[cfg(not(target_os = "macos"))]
pub(super) fn flush_default(_directory: &Path) -> Result<(), String> {
    nix::unistd::sync();
    Ok(())
}
