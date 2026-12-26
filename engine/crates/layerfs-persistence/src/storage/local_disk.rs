//! Whether a directory is on a local, disk-backed filesystem: the check a
//! SQLite Store's directory passes before it is opened (the Store service's
//! kernel guard), and the one a merge's spill directory passes before any
//! merge spills there (`merge_spill.rs`: never tmpfs, never RAM).
use std::path::Path;

/// Filesystems that hold a Store or a merge's spill: ext4, xfs and btrfs.
#[cfg(target_os = "linux")]
const LOCAL: [(nix::sys::statfs::FsType, &str); 3] = [
    (nix::sys::statfs::EXT4_SUPER_MAGIC, "ext4"),
    (nix::sys::statfs::XFS_SUPER_MAGIC, "xfs"),
    (nix::sys::statfs::BTRFS_SUPER_MAGIC, "btrfs"),
];

/// Filesystems local to one kernel that are not local disks: a refusal names
/// them (a spill folder meets them most often), and [`one_kernel`] trusts
/// their `flock`s.
#[cfg(target_os = "linux")]
const NAMED: [(nix::sys::statfs::FsType, &str); 2] = [
    (nix::sys::statfs::TMPFS_MAGIC, "tmpfs"),
    (nix::sys::statfs::OVERLAYFS_SUPER_MAGIC, "overlayfs"),
];

/// Why a directory is not on a local disk filesystem.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NotLocal {
    /// `statfs` failed: the directory is missing or cannot be examined.
    Unexamined(String),
    /// It is on another filesystem: its type, on Linux its name when known
    /// and `0x<magic>` (`tmpfs (0x1021994)`), on macOS its name.
    Other(String),
}

impl std::fmt::Display for NotLocal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unexamined(error) => write!(f, "cannot be examined: {error}"),
            Self::Other(kind) => write!(f, "is on filesystem {kind}, not {LOCAL_NAMES}"),
        }
    }
}

/// The filesystems [`local_filesystem`] accepts, for messages.
#[cfg(target_os = "linux")]
pub const LOCAL_NAMES: &str = "ext4, xfs or btrfs";
/// The filesystems [`local_filesystem`] accepts, for messages.
#[cfg(windows)]
pub const LOCAL_NAMES: &str = "local NTFS";
#[cfg(not(any(target_os = "linux", windows)))]
pub const LOCAL_NAMES: &str = "apfs or hfs";

/// The name of the local disk filesystem holding `directory`, from an
/// allowlist (Linux: ext4, xfs, btrfs; macOS: apfs, hfs); anything else,
/// tmpfs included, is [`NotLocal`].
pub fn local_filesystem(directory: &Path) -> Result<&'static str, NotLocal> {
    #[cfg(target_os = "linux")]
    {
        let stat = nix::sys::statfs::statfs(directory)
            .map_err(|error| NotLocal::Unexamined(error.to_string()))?;
        let kind = stat.filesystem_type();
        LOCAL
            .iter()
            .find(|(magic, _)| *magic == kind)
            .map(|(_, name)| *name)
            .ok_or_else(|| {
                let named = NAMED.iter().find(|(magic, _)| *magic == kind);
                NotLocal::Other(match named {
                    Some((_, name)) => format!("{name} (0x{:x})", kind.0),
                    None => format!("0x{:x}", kind.0),
                })
            })
    }
    #[cfg(target_os = "macos")]
    {
        let stat = nix::sys::statfs::statfs(directory)
            .map_err(|error| NotLocal::Unexamined(error.to_string()))?;
        match stat.filesystem_type_name() {
            "apfs" => Ok("apfs"),
            "hfs" => Ok("hfs"),
            other => Err(NotLocal::Other(other.to_owned())),
        }
    }
    #[cfg(windows)]
    {
        layerfs_win32::ntfs::local(directory)
            .map(|_| "ntfs")
            .map_err(|e| NotLocal::Unexamined(e.to_string()))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = directory;
        Err(NotLocal::Other("of an unsupported platform".to_owned()))
    }
}

/// Whether `directory`'s filesystem is local to this kernel, so an `flock`
/// there covers every process that can reach it: a local disk
/// ([`local_filesystem`]), or on Linux tmpfs or overlayfs. Not NFS or SMB,
/// whose locks another host may not see.
pub fn one_kernel(directory: &Path) -> bool {
    #[cfg(target_os = "linux")]
    if let Ok(stat) = nix::sys::statfs::statfs(directory) {
        let kind = stat.filesystem_type();
        if NAMED.iter().any(|(magic, _)| *magic == kind) {
            return true;
        }
    }
    local_filesystem(directory).is_ok()
}
