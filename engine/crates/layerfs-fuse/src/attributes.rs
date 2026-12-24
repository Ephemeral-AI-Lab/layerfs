//! Stable kernel identities and checked projection of portable attributes.
use fuser::{Errno, FileAttr, FileType, INodeNo};
use layerfs_content::object::inode_leaf::InodeKind;
use layerfs_vfs::requests::Declined;
use layerfs_vfs::{inode_number, inode_serial, InodeNumberRefusal, Refusal, ViewStat};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The buffer an empty regular file suggests (`st_blksize`): a program that
/// opens one is about to write it. Those that follow the suggestion (Python's
/// files) then write 64 KiB a request instead of one page, and C's stdio fills
/// its whole 8 KiB. It says nothing about how a file is stored.
pub const EMPTY_FILE_BUFFER_BYTES: u32 = 64 * 1024;
/// The same for every other file: one page. A program that seeks in a file
/// fills its whole buffer each time, and glibc's `opendir` allocates what a
/// directory suggests, beyond its own 32 KiB.
pub(crate) const PAGE_BUFFER_BYTES: u32 = 4096;

#[derive(Clone, Copy, Debug)]
pub struct Identity {
    pub root: u64,
    pub uid: u32,
    pub gid: u32,
}
impl Identity {
    /// The kernel inode of `serial`: the number both kernel routes show for
    /// it ([`layerfs_vfs::inode_number`]), so NFS's `fileid` is the same.
    pub fn inode(self, serial: u64) -> Result<INodeNo, Errno> {
        inode_number(self.root, serial).map(INodeNo).map_err(errno)
    }
    /// The serial a kernel inode shows ([`layerfs_vfs::inode_serial`]).
    pub fn serial(self, inode: INodeNo) -> Result<u64, Errno> {
        inode_serial(self.root, inode.0).map_err(errno)
    }
    pub fn attributes(self, value: &ViewStat) -> Result<FileAttr, Errno> {
        let time = timestamp(
            value.metadata.mtime_seconds,
            value.metadata.mtime_nanoseconds,
        )?;
        let kind = match value.kind {
            InodeKind::RegularFile => FileType::RegularFile,
            InodeKind::Directory => FileType::Directory,
            InodeKind::Symlink => FileType::Symlink,
        };
        let nlink = if kind == FileType::Directory {
            // A directory's count is projected, not stored: 0 once it is
            // removed; while it has a name (the root always has) its own
            // name and its `.`, plus the `..` of each child directory. The
            // namespace reference count is not part of it.
            if value.namespace_refs == 0 && value.serial != self.root {
                0
            } else {
                value
                    .subdirs
                    .checked_add(2)
                    .and_then(|links| u32::try_from(links).ok())
                    .ok_or(Errno::EOVERFLOW)?
            }
        } else {
            u32::try_from(value.namespace_refs).map_err(|_| Errno::EOVERFLOW)?
        };
        let perm = u16::try_from(value.metadata.mode).map_err(|_| Errno::EOVERFLOW)?;
        Ok(FileAttr {
            ino: self.inode(value.serial)?,
            size: value.logical_len,
            blocks: value.logical_len / 512 + u64::from(value.logical_len % 512 != 0),
            atime: time,
            mtime: time,
            ctime: time,
            crtime: time,
            kind,
            perm,
            nlink,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: match (kind, value.logical_len) {
                (FileType::RegularFile, 0) => EMPTY_FILE_BUFFER_BYTES,
                _ => PAGE_BUFFER_BYTES,
            },
            flags: 0,
        })
    }
}
fn errno(value: InodeNumberRefusal) -> Errno {
    match value {
        InodeNumberRefusal::Stale => Errno::ESTALE,
        InodeNumberRefusal::Overflow => Errno::EOVERFLOW,
    }
}
fn timestamp(seconds: i64, nanos: u32) -> Result<SystemTime, Errno> {
    if nanos >= 1_000_000_000 {
        return Err(Errno::EOVERFLOW);
    }
    let value = if seconds >= 0 {
        UNIX_EPOCH.checked_add(Duration::new(seconds as u64, nanos))
    } else if nanos == 0 {
        UNIX_EPOCH.checked_sub(Duration::from_secs(seconds.unsigned_abs()))
    } else {
        UNIX_EPOCH.checked_sub(Duration::new(
            seconds.unsigned_abs() - 1,
            1_000_000_000 - nanos,
        ))
    };
    value.ok_or(Errno::EOVERFLOW)
}
pub(crate) fn refusal(value: Refusal) -> Errno {
    match value {
        Refusal::Exists => Errno::EEXIST,
        Refusal::Missing => Errno::ENOENT,
        Refusal::NotDirectory => Errno::ENOTDIR,
        Refusal::IsDirectory => Errno::EISDIR,
        Refusal::NotEmpty => Errno::ENOTEMPTY,
        Refusal::NotPermitted => Errno::EPERM,
        Refusal::Unsupported => Errno::EOPNOTSUPP,
        Refusal::Invalid | Refusal::AncestryRequired | Refusal::AncestryMismatch => Errno::EINVAL,
        Refusal::TooManyLinks => Errno::EMLINK,
        Refusal::TooLarge => Errno::EFBIG,
    }
}
/// A definite no-effect answer of a mutation as the errno the caller sees.
pub(crate) fn declined(value: Declined) -> Errno {
    match value {
        Declined::Refused(reason) => refusal(reason),
        Declined::NoSpace => Errno::ENOSPC,
        Declined::Contended => Errno::EAGAIN,
        Declined::TargetTooLong => Errno::ENAMETOOLONG,
    }
}
