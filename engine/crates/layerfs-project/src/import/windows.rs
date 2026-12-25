//! Observe NTFS source objects without following junctions or reparse points.
use std::{
    fs::{File, OpenOptions},
    io,
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};
// FILE_FLAG_OPEN_REPARSE_POINT and FILE_FLAG_BACKUP_SEMANTICS.
pub(super) const OPEN_REPARSE_POINT: u32 = 0x00200000;
const OPEN_DIRECTORY: u32 = 0x02000000;

pub(crate) struct Metadata {
    base: std::fs::Metadata,
    identity: (u64, u64, i64),
}
impl std::ops::Deref for Metadata {
    type Target = std::fs::Metadata;
    fn deref(&self) -> &Self::Target {
        &self.base
    }
}
impl Metadata {
    pub fn dev(&self) -> u64 {
        self.identity.0
    }
    pub fn ino(&self) -> u64 {
        self.identity.1
    }
    pub fn mode(&self) -> u32 {
        if self.is_dir() {
            0o755
        } else if self.permissions().readonly() {
            0o444
        } else {
            0o644
        }
    }
    pub fn mtime(&self) -> i64 {
        (self.last_write_time() / 10_000_000) as i64 - 11_644_473_600
    }
    pub fn mtime_nsec(&self) -> i64 {
        (self.last_write_time() % 10_000_000) as i64 * 100
    }
    pub fn ctime(&self) -> i64 {
        self.identity.2.div_euclid(10_000_000) - 11_644_473_600
    }
    pub fn ctime_nsec(&self) -> i64 {
        self.identity.2.rem_euclid(10_000_000) * 100
    }
}
pub(crate) fn file_metadata(file: &File) -> io::Result<Metadata> {
    Ok(Metadata {
        base: file.metadata()?,
        identity: layerfs_win32::ntfs::source_info(file)?,
    })
}
pub(crate) fn symlink_metadata(path: &Path) -> io::Result<Metadata> {
    if path.to_str().is_none() {
        return Err(io::Error::other("source path is not Unicode"));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(OPEN_DIRECTORY | OPEN_REPARSE_POINT)
        .open(path)?;
    file_metadata(&file)
}
pub(crate) fn outside_source(source: &Metadata, placement: &Path) -> crate::ProjectResult<()> {
    for ancestor in std::fs::canonicalize(placement)?.ancestors() {
        let current = symlink_metadata(ancestor)?;
        if (source.dev(), source.ino()) == (current.dev(), current.ino()) {
            return Err(crate::ProjectError::BackingInsideSource);
        }
    }
    Ok(())
}
