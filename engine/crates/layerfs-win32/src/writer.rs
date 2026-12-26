//! One byte in a dedicated per-directory file serializes SQLite writers without touching SQLite locks.
use std::{
    fs::{File, OpenOptions},
    io,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
};
use windows_sys::Win32::{
    Foundation::ERROR_LOCK_VIOLATION, Storage::FileSystem::*, System::IO::OVERLAPPED,
};

/// A held byte-range lock. Closing the handle also releases it after a crash.
pub struct Lane(File);

impl Lane {
    /// Wait once, or probe once and return None on contention.
    pub fn acquire(dir: &Path, wait: bool) -> io::Result<Option<Self>> {
        crate::private::check(dir)?;
        let path = dir.join(".layerfs-writer");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)?;
        crate::ntfs::checked_file(&file, &path)?;
        let flags = LOCKFILE_EXCLUSIVE_LOCK | if wait { 0 } else { LOCKFILE_FAIL_IMMEDIATELY };
        let mut range = OVERLAPPED::default();
        // SAFETY: synchronous handle, live range and one byte at offset zero.
        if unsafe { LockFileEx(file.as_raw_handle(), flags, 0, 1, 0, &mut range) } != 0 {
            return Ok(Some(Self(file)));
        }
        let e = io::Error::last_os_error();
        if !wait && e.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
            Ok(None)
        } else {
            Err(e)
        }
    }
    /// Return the held lane on a failed unlock to preserve custody.
    pub fn release(self) -> Result<(), Self> {
        let mut range = OVERLAPPED::default();
        // SAFETY: same handle and range acquired above, still owned.
        if unsafe { UnlockFileEx(self.0.as_raw_handle(), 0, 1, 0, &mut range) } == 0 {
            Err(self)
        } else {
            Ok(())
        }
    }
}
