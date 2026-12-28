//! Last-owner file deletion after checked connection close and terminal fencing.
use super::workspaces::Workspaces;
use std::{
    io,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Weak,
    },
};

pub struct Backing {
    pub path: PathBuf,
    file: Option<std::fs::File>,
    namespace: i64,
    incarnation: [u8; 32],
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    pool: Weak<Workspaces>,
    terminal: AtomicBool,
    closed: AtomicBool,
}
impl Backing {
    pub fn new(
        path: PathBuf,
        namespace: i64,
        incarnation: [u8; 32],
        pool: Weak<Workspaces>,
    ) -> io::Result<Self> {
        #[cfg(not(windows))]
        let file = std::fs::File::open(&path)?;
        #[cfg(windows)]
        let file = {
            // The newly created Overlay still holds its non-delete-sharing
            // parent and file. Keep the name pinned past the SQLite close.
            use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
            let file = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(3)
                .custom_flags(0x0020_0000)
                .open(&path)?;
            if file.metadata()?.file_attributes() & 0x400 != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "overlay reparse point",
                ));
            }
            file
        };
        let metadata = file.metadata()?;
        #[cfg(unix)]
        let named = std::fs::symlink_metadata(&path)?;
        #[cfg(unix)]
        let (device, inode, links) = {
            use std::os::unix::fs::MetadataExt;
            if !named.is_file() || (named.dev(), named.ino()) != (metadata.dev(), metadata.ino()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "overlay path identity",
                ));
            }
            (metadata.dev(), metadata.ino(), metadata.nlink())
        };
        #[cfg(unix)]
        let valid = metadata.is_file() && links == 1;
        #[cfg(windows)]
        let valid = metadata.is_file();
        #[cfg(not(any(unix, windows)))]
        let valid = false;
        if !valid {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "overlay file identity",
            ));
        }
        Ok(Self {
            path,
            file: Some(file),
            namespace,
            incarnation,
            #[cfg(unix)]
            device,
            #[cfg(unix)]
            inode,
            pool,
            terminal: AtomicBool::new(false),
            closed: AtomicBool::new(false),
        })
    }
    pub fn terminal(&self) {
        self.terminal.store(true, Ordering::Release);
    }
    pub fn closed(&self) {
        self.closed.store(true, Ordering::Release);
    }
    fn delete(&self) -> io::Result<()> {
        #[cfg(unix)]
        let metadata = std::fs::symlink_metadata(&self.path)?;
        #[cfg(unix)]
        let original = self
            .file
            .as_ref()
            .expect("retained identity file")
            .metadata()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if !metadata.is_file()
                || metadata.nlink() != 1
                || original.nlink() != 1
                || (original.dev(), original.ino()) != (self.device, self.inode)
                || (metadata.dev(), metadata.ino()) != (self.device, self.inode)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "overlay deletion identity",
                ));
            }
        }
        #[cfg(not(unix))]
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "overlay deletion platform",
        ));
        #[cfg(unix)]
        std::fs::remove_file(&self.path)
    }
}
impl Drop for Backing {
    fn drop(&mut self) {
        // A failed or unestablished close/terminal fence never authorizes unlink.
        if !self.terminal.load(Ordering::Acquire) || !self.closed.load(Ordering::Acquire) {
            return;
        }
        let deleted = self.delete();
        let file = self.file.take().expect("retained identity file");
        let result = match deleted {
            Ok(()) => {
                drop(file);
                Ok(())
            }
            Err(cause) => Err((cause, file)),
        };
        if let Some(pool) = self.pool.upgrade() {
            pool.deleted(self.namespace, self.incarnation, result);
        }
    }
}
