//! Read-only host inputs on the Store drive. Ancestor guards are kept
//! by the scanner for the duration of a directory read or construction.
use super::{disk_path, exact, invalid, native, FileId, Store};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;

impl Store {
    pub(super) fn input_name(&self, path: &Path) -> io::Result<String> {
        let name = disk_path(path)?;
        let store = disk_path(&self.path)?;
        if !name[..3].eq_ignore_ascii_case(&store[..3]) {
            return Err(invalid());
        }
        Ok(name)
    }

    /// Open a scanned child without following a reparse point. Validate
    /// all components before the open, including device names and streams.
    /// During a file read, exclude writers as well as rename and deletion.
    pub fn open_init_input(&self, path: &Path, directory: bool) -> io::Result<File> {
        self.input_name(path)?;
        const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const BACKUP_SEMANTICS: u32 = 0x0200_0000;
        OpenOptions::new()
            .read(true)
            .share_mode(if directory { 3 } else { 1 })
            .custom_flags(OPEN_REPARSE_POINT | if directory { BACKUP_SEMANTICS } else { 0 })
            .open(path)
    }

    /// Identify the live input handle, including a pinned directory.
    /// Reject a different volume, name, kind, reparse point or file alias.
    /// A source is read-only input, never a private Store or a lock file.
    pub fn init_identity(&self, file: &File, path: &Path, directory: bool) -> io::Result<FileId> {
        let name = self.input_name(path)?;
        let id = native::identity(file, directory)?;
        if id.volume != self.id.volume {
            return Err(invalid());
        }
        exact(file, &name)?;
        Ok(id)
    }
}
