//! One fresh numeric Workspace on a private local NTFS volume. Never
//! adopt an existing file or sweep a directory after an interrupted run.
use super::{invalid, native, Directory, FileId};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// The private parent chain pinned before the owner's exclusive create.
pub struct WorkspaceSlot {
    parent: Directory,
    path: PathBuf,
}

/// A live handle to the original file. The file index cannot be recycled
/// while this handle remains open, even if a name is replaced after close.
pub struct WorkspaceFile {
    slot: WorkspaceSlot,
    original: File,
    id: FileId,
}

const READ_CONTROL: u32 = 0x0002_0000;
const READ_ATTRIBUTES: u32 = 0x80;
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;

fn absent(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Err(e) if e.raw_os_error() == Some(2) => Ok(()),
        Err(e) => Err(e),
        Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
    }
}

impl WorkspaceSlot {
    /// Reserve no space and create no file. The caller still has to use
    /// create_new and may only bind a successful creation.
    pub fn prepare(path: &Path, namespace: i64) -> io::Result<Self> {
        if namespace <= 0
            || path.file_name() != Some(std::ffi::OsStr::new(&format!("{namespace}.sqlite")))
        {
            return Err(invalid());
        }
        let parent = Directory::parent(path)?;
        absent(path)?;
        Ok(Self {
            parent,
            path: path.to_owned(),
        })
    }

    /// The newly created Overlay still holds its deny-delete file handle.
    /// A metadata-only witness can outlive it without blocking the later
    /// exclusive open for deletion.
    pub fn bind(self) -> io::Result<WorkspaceFile> {
        let original = OpenOptions::new()
            .access_mode(READ_CONTROL | READ_ATTRIBUTES)
            .share_mode(7)
            .custom_flags(OPEN_REPARSE_POINT)
            .open(&self.path)?;
        let id = self.parent.verify(&original, &self.path)?;
        Ok(WorkspaceFile {
            slot: self,
            original,
            id,
        })
    }
}

impl WorkspaceFile {
    fn mark(&self) -> io::Result<()> {
        const READ_DATA: u32 = 1;
        const DELETE: u32 = 0x0001_0000;
        let path = &self.slot.path;
        // Recheck the private parent and original handle. The pinned
        // ancestors stay open until after the final absence observation.
        let now = Directory::parent(path)?;
        if now.verify(&self.original, path)? != self.id {
            return Err(invalid());
        }
        let target = OpenOptions::new()
            .access_mode(READ_DATA | READ_CONTROL | READ_ATTRIBUTES | DELETE)
            .share_mode(0)
            .custom_flags(OPEN_REPARSE_POINT)
            .open(path)?;
        if now.verify(&target, path)? != self.id {
            return Err(invalid());
        }
        native::dispose(&target)
    }

    /// Consume the last owner's authority only after confirmed terminal
    /// unmount and checked SQLite close. On refusal retain the witness.
    /// A successful disposition request alone never establishes absence.
    pub fn remove_after_close(self) -> Result<(), (io::Error, Option<File>)> {
        if let Err(error) = self.mark() {
            return Err((error, Some(self.original)));
        }
        drop(self.original);
        absent(&self.slot.path).map_err(|error| (error, None))
    }
}
