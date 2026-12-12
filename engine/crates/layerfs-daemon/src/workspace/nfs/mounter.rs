//! Host NFS client helpers, post-install attribute refresh, and default volume flush.
use super::helper::Helper;
use std::path::{Path, PathBuf};

/// Largest write and read the export negotiates: FSINFO's `wtmax`/`rtmax`
/// (`layerfs_nfs::TRANSFER_WINDOW`, 256 KiB = one engine write window) and the
/// `rsize`/`wsize` it asks the host client to mount with. One source: the
/// receipt, the mount options and FSINFO cannot drift apart.
pub(super) const WINDOW: u32 = layerfs_nfs::TRANSFER_WINDOW;

/// One mode-preserving chmod of each path below `root`, through the host's
/// NFS client, in order and at most once each. A symbolic link (chmod would
/// follow it), a path that is gone and a path that now names another inode
/// than its serial are skipped. Each chmod asks the mode the client shows
/// and is marked with exactly that mode first, so the export answers it
/// without a change; a client chmod to another mode is still applied, and
/// stays (see `layerfs_nfs::kernel::refresh`). Stops when the export is gone.
pub(super) fn refresh(root: &Path, refresher: &layerfs_nfs::Refresher, paths: &[(u64, PathBuf)]) {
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
