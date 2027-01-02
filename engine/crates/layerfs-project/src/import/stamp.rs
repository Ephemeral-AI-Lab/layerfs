//! What the host says of one entry, to tell whether it changed since.
use std::{fs::Metadata, os::unix::fs::MetadataExt};

/// Host identity and change evidence observed for one source inode.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct Stamp {
    pub dev: u64,
    pub ino: u64,
    pub len: u64,
    pub mode: u32,
    pub mtime: i64,
    pub mtime_nsec: i64,
    pub ctime: i64,
    pub ctime_nsec: i64,
}
impl Stamp {
    pub(crate) fn of(metadata: &Metadata) -> Self {
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
            len: metadata.len(),
            mode: metadata.mode(),
            mtime: metadata.mtime(),
            mtime_nsec: metadata.mtime_nsec(),
            ctime: metadata.ctime(),
            ctime_nsec: metadata.ctime_nsec(),
        }
    }
    /// True while `metadata` is still the same unchanged regular file.
    pub(crate) fn matches_file(&self, metadata: &Metadata) -> bool {
        metadata.is_file() && !metadata.file_type().is_symlink() && *self == Self::of(metadata)
    }
}
