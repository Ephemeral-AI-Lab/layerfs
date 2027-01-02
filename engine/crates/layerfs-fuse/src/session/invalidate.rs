//! Kernel cache invalidation for one mount, after an install whose names,
//! bytes, links, attributes or serials differ from what the Workspace showed.
//!
//! Each call is one notification write. An entry or inode the kernel does not
//! cache answers ENOENT, which fuser reports as success; nothing is retried.
//!
//! `Deferred` sends the one invalidation a WRITE reply can owe (see
//! `request/mutate.rs`) from the mount's page thread, after that reply.
use crate::attributes::Identity;
use fuser::{Errno, Notifier};
use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Write},
    os::fd::OwnedFd,
    sync::{mpsc, Arc, OnceLock},
    thread,
};

/// Any name a folder may have: [`Invalidator::answered`] asks for its
/// folder's lock, not for the name. A file of this name is looked up again.
const ANY_NAME: &[u8] = b".layerfs";

/// `FUSE_NOTIFY_INVAL_ENTRY` and its flag `FUSE_EXPIRE_ONLY` (ABI 7.38).
const INVAL_ENTRY: i32 = 3;
const EXPIRE_ONLY: u32 = 1;

/// Sends entry and inode invalidations to one mounted connection.
#[derive(Clone)]
pub struct Invalidator {
    notifier: Notifier,
    /// The connection `notifier` writes to, for [`Self::expire`], which it
    /// does not have. As `notifier` does, it keeps the connection open.
    device: Arc<File>,
    identity: Identity,
}

fn errno(errno: Errno) -> io::Error {
    io::Error::from_raw_os_error(errno.code())
}

impl Invalidator {
    pub(super) fn new(notifier: Notifier, device: OwnedFd, identity: Identity) -> Self {
        let device = Arc::new(device.into());
        Self {
            notifier,
            device,
            identity,
        }
    }

    /// Drops the attributes and every cached page (or directory listing) of
    /// the inode with this serial.
    pub fn inode(&self, serial: u64) -> io::Result<()> {
        let inode = self.identity.inode(serial).map_err(errno)?;
        self.notifier.inval_inode(inode, 0, 0)
    }

    /// Drops the attributes of the folder with this serial, not its listing:
    /// the kernel asks for them before the next step into it.
    pub fn attributes(&self, serial: u64) -> io::Result<()> {
        let inode = self.identity.inode(serial).map_err(errno)?;
        self.notifier.inval_inode(inode, -1, 0)
    }

    /// Returns once the kernel took in every LOOKUP answer this folder was
    /// sent before the call. The kernel makes the inode an answer names only
    /// when the program that asked runs again, and until then an
    /// [`Self::inode`] of it finds nothing to drop. The program holds the
    /// folder's lock from its question to that point, and an entry
    /// notification takes the same lock.
    pub fn answered(&self, folder: u64) -> io::Result<()> {
        self.entry_bytes(folder, ANY_NAME)
    }

    /// Drops the cached binding of `name` in the directory with this serial.
    pub fn entry(&self, parent: u64, name: &str) -> io::Result<()> {
        self.entry_bytes(parent, name.as_bytes())
    }

    /// [`Self::entry`] for a name of any bytes.
    pub fn entry_bytes(&self, parent: u64, name: &[u8]) -> io::Result<()> {
        use std::os::unix::ffi::OsStrExt;
        let inode = self.identity.inode(parent).map_err(errno)?;
        self.notifier.inval_entry(inode, OsStr::from_bytes(name))
    }

    /// Ends the lifetime of the cached binding of `name`: the kernel looks it
    /// up before it uses it again. The binding, its file and the pages stay,
    /// and are used on when the answer is the same file. A kernel before 6.2
    /// does not know the flag and drops them ([`Self::entry_bytes`]).
    pub fn expire(&self, parent: u64, name: &[u8]) -> io::Result<()> {
        let inode = self.identity.inode(parent).map_err(errno)?;
        let long = |_| io::Error::from(io::ErrorKind::InvalidInput);
        // `fuse_out_header`, `fuse_notify_inval_entry_out`, the name, a NUL.
        let mut notice = vec![0; 32];
        notice.extend_from_slice(name);
        notice.push(0);
        let length = u32::try_from(notice.len()).map_err(long)?;
        let name = u32::try_from(name.len()).map_err(long)?;
        notice[..4].copy_from_slice(&length.to_ne_bytes());
        notice[4..8].copy_from_slice(&INVAL_ENTRY.to_ne_bytes());
        notice[16..24].copy_from_slice(&inode.0.to_ne_bytes());
        notice[24..28].copy_from_slice(&name.to_ne_bytes());
        notice[28..32].copy_from_slice(&EXPIRE_ONLY.to_ne_bytes());
        // One write is one notification, taken whole or refused.
        match (&*self.device).write_all(&notice) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            sent => sent,
        }
    }
}

/// Inodes whose cached pages a WRITE reply left wrong. An `O_APPEND` write
/// the daemon placed at the Workspace's end was copied by the kernel into its
/// page cache at the end it caches; when the two differ, the inode's pages are
/// invalidated once the reply is sent. An invalidation waits for pages a
/// writer keeps locked until its request is answered, so it never runs on a
/// receive loop: one page thread per mount sends them in order. The thread
/// ends when the mount's callbacks are dropped.
#[derive(Clone, Default)]
pub(crate) struct Deferred(Arc<OnceLock<mpsc::Sender<u64>>>);

impl Deferred {
    /// Queues the inode's invalidation. Before the page thread runs nothing
    /// was replied, so nothing can be cached wrongly.
    pub(crate) fn pages(&self, serial: u64) {
        if let Some(pages) = self.0.get() {
            let _ = pages.send(serial);
        }
    }

    /// Starts the page thread over the serving connection's invalidator.
    pub(super) fn serve(&self, invalidator: Invalidator, name: String) -> io::Result<()> {
        let (pages, serials) = mpsc::channel();
        thread::Builder::new().name(name).spawn(move || {
            for serial in serials {
                let _ = invalidator.inode(serial);
            }
        })?;
        let _ = self.0.set(pages);
        Ok(())
    }
}
