//! Last-owner file deletion after checked connection close and terminal fencing.
use super::workspaces::Workspaces;
use std::{
    io,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, OnceLock, Weak,
    },
};

pub struct Backing {
    pub path: PathBuf,
    #[cfg(not(windows))]
    file: Option<std::fs::File>,
    #[cfg(windows)]
    file: Option<layerfs_os::windows_store::WorkspaceFile>,
    namespace: i64,
    incarnation: [u8; 32],
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    pool: Weak<Workspaces>,
    terminal: AtomicBool,
    pub closed: OnceLock<Result<(), Arc<crate::OwnerError>>>,
}
impl Backing {
    pub fn new(
        path: PathBuf,
        namespace: i64,
        incarnation: [u8; 32],
        pool: Weak<Workspaces>,
        #[cfg(windows)] slot: layerfs_os::windows_store::WorkspaceSlot,
    ) -> io::Result<Self> {
        #[cfg(not(windows))]
        let file = std::fs::File::open(&path)?;
        #[cfg(windows)]
        let file = slot.bind()?;
        #[cfg(unix)]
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
        #[cfg(not(any(unix, windows)))]
        let valid = false;
        #[cfg(not(windows))]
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
            closed: OnceLock::new(),
        })
    }
    pub fn terminal(&self) {
        self.terminal.store(true, Ordering::Release);
    }
    #[cfg(not(windows))]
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
        if !self.terminal.load(Ordering::Acquire) || !matches!(self.closed.get(), Some(Ok(()))) {
            return;
        }
        #[cfg(not(windows))]
        let deleted = self.delete();
        let file = self.file.take().expect("retained identity file");
        #[cfg(not(windows))]
        let result = match deleted {
            Ok(()) => {
                drop(file);
                Ok(())
            }
            Err(cause) => Err(crate::OwnerError::Deletion {
                cause,
                backing: file,
            }),
        };
        #[cfg(windows)]
        let result = file
            .remove_after_close()
            .map_err(|(cause, retained)| match retained {
                Some(backing) => crate::OwnerError::Deletion { cause, backing },
                None => crate::OwnerError::Io(cause),
            });
        if let Some(pool) = self.pool.upgrade() {
            pool.deleted(self.namespace, self.incarnation, result);
        }
    }
}
