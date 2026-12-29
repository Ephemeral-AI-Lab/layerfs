//! The kernel inode number of a Workspace serial, the same on every kernel
//! route: FUSE's `ino` and NFS's `fileid`.
//!
//! The mount's root is inode 1, which FUSE reserves for it; every other
//! serial is shown one above itself, even when the root's own serial is
//! not one. One rule for both routes keeps a file's number the same
//! whichever route a program sees it through. git records it in `.git/index`: a
//! number that differed between a host's NFS mount and a Sandbox's FUSE
//! mount made git read and hash every tracked file again (#1254). Project Init
//! writes it into the git indexes it imports.

/// The kernel inode number of the mount's root.
pub const ROOT_INODE: u64 = 1;

/// Why a serial or a kernel inode number has no counterpart.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InodeNumberRefusal {
    /// Serial 0, which names no inode, or a number no serial is shown as.
    Stale,
    /// A serial with no number one above it.
    Overflow,
}

/// The kernel inode number of `serial` in a mount whose root is `root`:
/// [`ROOT_INODE`] for the root, else the serial plus one. Reversible by
/// [`inode_serial`].
pub fn inode_number(root: u64, serial: u64) -> Result<u64, InodeNumberRefusal> {
    if serial == 0 {
        return Err(InodeNumberRefusal::Stale);
    }
    if serial == root {
        return Ok(ROOT_INODE);
    }
    serial.checked_add(1).ok_or(InodeNumberRefusal::Overflow)
}

/// The serial a kernel inode number shows in a mount whose root is `root`:
/// the inverse of [`inode_number`]. A number no serial is shown as (0, or
/// the number one above the root's own serial) is stale.
pub fn inode_serial(root: u64, inode: u64) -> Result<u64, InodeNumberRefusal> {
    if inode == ROOT_INODE {
        return Ok(root);
    }
    match inode.checked_sub(1) {
        Some(serial) if serial != 0 && serial != root => Ok(serial),
        _ => Err(InodeNumberRefusal::Stale),
    }
}
