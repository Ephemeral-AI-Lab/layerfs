//! The macOS host client's default mount and unmount, made in-process.
//!
//! [`Mounter::host`] runs `/sbin/mount_nfs` and `/sbin/umount` as helper
//! processes. When a helper is one of those defaults *and* came from
//! `Mounter::host` rather than from a `LAYERFS_NFS_*` configuration, the
//! daemon makes the same call itself instead: `mount(2)` of type `nfs` with
//! the XDR argument block (`NFS_ARGSVERSION_XDR`) `mount_nfs` builds from the
//! default options, or `unmount(2)` gated by `unmount_checked`. That saves the
//! helper's process start, option parsing and exit polling. A configured
//! helper runs as its process even when its words are exactly the default's:
//! the configuration decides, not the parsed command.
//!
//! One attempt, as the helper's: the call runs on its own thread and is
//! waited for at most the helper deadline. A call still inside the kernel
//! then is reported [`Ran::Interrupted`] with its end not observed, exactly
//! as a helper that did not finish; it is never repeated.
use super::{
    helper::{Helper, Ran},
    mounter::{Mounter, WINDOW},
};
use nix::libc;
use std::{
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::Duration,
};

/// `NFS_ARGSVERSION_XDR` and `NFS_XDRARGS_VERSION_0` (`<nfs/nfs.h>`).
const ARGS_VERSION_XDR: u32 = 88;
const XDR_ARGS_VERSION_0: u32 = 0;
/// Attributes present: flags, version, read/write/readdir sizes, readahead,
/// the four attribute-cache bounds, lock mode, socket type, NFS and MOUNT
/// ports, request timeout, soft retry count, locations and VFS mount flags
/// (word 0); the root-directory attribute-cache bounds (word 1).
const ATTRIBUTES: [u32; 2] = [0x0067_cffb, 0x0000_0006];
/// `soft`, `intr`, `dumbtimer`, `mutejukebox`, `nfc` (`NFS_MFLAG_*` bits
/// 0, 1, 4, 8, 14), each both masked and set.
const MOUNT_FLAGS: u32 = 0x0000_4113;
/// `locallocks`: `NFS_LOCK_MODE_LOCAL`.
const LOCK_MODE_LOCAL: u32 = 2;
/// `actimeo=60` for regular files, directories and the root directory.
const ATTRIBUTE_CACHE_SECONDS: u32 = 60;
/// `timeo=300` (tenths of a second) and `retrans=6`.
const REQUEST_TIMEOUT_SECONDS: u32 = 30;
const SOFT_RETRIES: u32 = 6;
/// `dsize=131072` (matching `DIRECTORY_PREFERENCE`) and `readahead=64`.
const READDIR_SIZE: u32 = layerfs_nfs::DIRECTORY_PREFERENCE;
const READAHEAD: u32 = 64;
const SERVER: &str = "127.0.0.1";

/// `Some` when `helper` is one of the host defaults, made in-process.
pub(super) fn run(helper: &Helper, port: u16, directory: &str, wait: Duration) -> Option<Ran> {
    let host = Mounter::host();
    let call = if *helper == host.mount {
        Call::Mount(port)
    } else if *helper == host.unmount {
        Call::Unmount(false)
    } else if *helper == host.force {
        Call::Unmount(true)
    } else {
        return None;
    };
    let directory = PathBuf::from(directory);
    let (sent, answer) = mpsc::channel();
    let spawned = thread::Builder::new()
        .name("layerfs-nfs-client".into())
        .spawn(move || drop(sent.send(call.make(&directory))));
    if let Err(error) = spawned {
        return Some(Ran::Failed(format!("{call:?} thread: {error}")));
    }
    Some(match answer.recv_timeout(wait) {
        Ok(Ok(())) => Ran::Done,
        Ok(Err(error)) if error.raw_os_error() == Some(libc::EBUSY) => {
            Ran::Busy(format!("{call:?}: {error}"))
        }
        Ok(Err(error))
            if matches!(call, Call::Unmount(_)) && error.raw_os_error() == Some(libc::EPERM) =>
        {
            Ran::Failed(format!("{call:?}: {error}{}", super::helper::REFUSED_CAUSE))
        }
        Ok(Err(error)) => Ran::Failed(format!("{call:?}: {error}")),
        Err(_) => Ran::Interrupted(
            format!("{call:?} did not return in {wait:?}; it may still end in the kernel"),
            false,
        ),
    })
}

#[derive(Clone, Copy, Debug)]
enum Call {
    Mount(u16),
    Unmount(bool),
}

impl Call {
    fn make(self, directory: &Path) -> std::io::Result<()> {
        match self {
            Call::Mount(port) => layerfs_os::process::mount_with_data(
                "nfs",
                directory,
                libc::MNT_NOATIME | libc::MNT_DONTBROWSE,
                &mut arguments(port),
            ),
            Call::Unmount(force) => {
                layerfs_os::process::unmount_checked(directory, force, |entry| {
                    entry.fstype == "nfs"
                })
            }
        }
    }
}

/// The argument block `mount_nfs` hands the kernel for the default options
/// of [`Mounter::host`] and `port` (as NFS and MOUNT port).
fn arguments(port: u16) -> Vec<u8> {
    let mut attributes = Xdr::default();
    attributes.words(&[1, MOUNT_FLAGS, 1, MOUNT_FLAGS]);
    attributes.words(&[3, WINDOW, WINDOW, READDIR_SIZE, READAHEAD]);
    for _ in 0..4 {
        attributes.words(&[ATTRIBUTE_CACHE_SECONDS, 0]);
    }
    attributes.word(LOCK_MODE_LOCAL);
    attributes.text("tcp");
    attributes.words(&[u32::from(port), u32::from(port)]);
    attributes.words(&[REQUEST_TIMEOUT_SECONDS, 0, SOFT_RETRIES]);
    // One location: one server, named and addressed by its loopback
    // address, no server info, the export root (no path components), no
    // location info.
    attributes.words(&[1, 1]);
    attributes.text(SERVER);
    attributes.word(1);
    attributes.text(SERVER);
    attributes.words(&[0, 0, 0]);
    attributes.word((libc::MNT_NOATIME | libc::MNT_DONTBROWSE) as u32);
    attributes.words(&[ATTRIBUTE_CACHE_SECONDS, 0, ATTRIBUTE_CACHE_SECONDS, 0]);
    let mut header = Xdr::default();
    header.words(&[ARGS_VERSION_XDR, 0, XDR_ARGS_VERSION_0]);
    header.word(ATTRIBUTES.len() as u32);
    header.words(&ATTRIBUTES);
    header.word(attributes.0.len() as u32);
    header.0.extend_from_slice(&attributes.0);
    let total = header.0.len() as u32;
    header.0[4..8].copy_from_slice(&total.to_be_bytes());
    header.0
}

/// Big-endian XDR words and strings.
#[derive(Default)]
struct Xdr(Vec<u8>);

impl Xdr {
    fn word(&mut self, value: u32) {
        self.0.extend_from_slice(&value.to_be_bytes());
    }
    fn words(&mut self, values: &[u32]) {
        for value in values {
            self.word(*value);
        }
    }
    /// Length, bytes, then zero padding to a four-byte boundary.
    fn text(&mut self, value: &str) {
        self.word(value.len() as u32);
        self.0.extend_from_slice(value.as_bytes());
        self.0.resize(self.0.len().next_multiple_of(4), 0);
    }
}
