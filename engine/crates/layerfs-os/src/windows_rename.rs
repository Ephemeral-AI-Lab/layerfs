//! One synchronous, non-replacing leaf rename on a Windows Client for NFS
//! handle. Only the caller that received the private UNC mount reply can
//! select the source. The request contains no destination path or root handle.
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io;
use std::mem::offset_of;
use std::net::Ipv4Addr;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;

// The Windows NFS client and LayerFS both admit at most 255 ASCII name bytes.
const MAXIMUM_NAME_BYTES: usize = 255;
const DELETE: u32 = 0x0001_0000;
const READ_ATTRIBUTES: u32 = 0x80;
const SHARE_READ_WRITE: u32 = 3;
const SHARE_ALL: u32 = 7;
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const BACKUP_SEMANTICS: u32 = 0x0200_0000;
const REPARSE_POINT: u32 = 0x400;
const FILE_RENAME_INFORMATION: u32 = 10;

// FILE_RENAME_INFORMATION. The flags/ReplaceIfExists union is zero. The
// trailing WCHAR array is counted in bytes, excluding a terminator.
#[repr(C)]
struct Rename {
    flags: u32,
    root: usize,
    bytes: u32,
    name: [u16; MAXIMUM_NAME_BYTES],
}

// IO_STATUS_BLOCK holds a pointer-sized union followed by ULONG_PTR.
#[repr(C)]
struct IoStatus {
    status: usize,
    information: usize,
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtSetInformationFile(
        file: *mut c_void,
        status: *mut IoStatus,
        info: *const Rename,
        bytes: u32,
        class: u32,
    ) -> i32;
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "expected a Windows NFS leaf name",
    )
}

/// The native client may translate non-ASCII names through its own code
/// page. Do not guess an encoding, allow a device, or permit a suffix that
/// the redirector could discard. A client bookkeeping name can mean unlink.
fn component(value: &str) -> io::Result<()> {
    if !value.is_ascii() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "NFS client encoding is unknown",
        ));
    }
    if value.is_empty()
        || value.len() > MAXIMUM_NAME_BYTES
        || value.ends_with([' ', '.'])
        || value
            .bytes()
            .any(|b| b.is_ascii_control() || b"\\/:*?\"<>|".contains(&b))
    {
        return Err(invalid());
    }
    let upper = value.to_ascii_uppercase();
    let stem = upper.split('.').next().unwrap_or_default().trim_end();
    if matches!(stem, "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || matches!(
            stem.as_bytes(),
            [b'C', b'O', b'M', b'0'..=b'9'] | [b'L', b'P', b'T', b'0'..=b'9']
        )
        || upper.strip_prefix(".NFS").is_some_and(|n| {
            let hex = |s: &str| s.bytes().all(|c| c.is_ascii_hexdigit());
            (n.len() == 24 && hex(n))
                || n.strip_prefix('.')
                    .and_then(|s| s.split_once('.'))
                    .is_some_and(|(a, b)| a.len() == 8 && b.len() == 4 && hex(a) && hex(b))
        })
    {
        return Err(invalid());
    }
    Ok(())
}

/// Validate a relative source and one new name with no filesystem access.
/// A slash separates source components. The new name is always a sibling.
pub fn validate(relative: &str, name: &str) -> io::Result<()> {
    component(name)?;
    for part in relative.split('/') {
        component(part)?;
    }
    let old = relative.rsplit('/').next().ok_or_else(invalid)?;
    if old.eq_ignore_ascii_case(name) {
        return Err(invalid());
    }
    Ok(())
}

/// An NFS entry opened by this caller, synchronously and without following
/// a reparse point. It is private to the one rename. No arbitrary, inherited
/// or overlapped handle can enter the native operation.
pub struct Source {
    file: File,
    request: Rename,
    _parents: Vec<File>,
}

impl Source {
    /// Open one existing entry below the exact Workspace's loopback share.
    /// The caller must have matched its live mount receipt and writable mode.
    pub fn open(host: Ipv4Addr, share: &str, relative: &str, name: &str) -> io::Result<Self> {
        validate(relative, name)?;
        // The controller supplies the exact private MNT path without its
        // initial slash. Only the fixed directory and one checked nonce
        // may precede the relative path. Hold the child like every parent.
        let child = share.strip_prefix("layerfs/");
        let nonce = child.unwrap_or(share);
        if !matches!(host.octets(), [127, 0, 1..=254, 1..=254])
            || nonce.len() != 32
            || !nonce
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err(invalid());
        }
        let share = if child.is_some() { "layerfs" } else { share };
        let mut path = PathBuf::from(format!(r"\\{}\{}", host, share));
        let mut parents = Vec::new();
        let mut parts = child.into_iter().chain(relative.split('/')).peekable();
        while let Some(part) = parts.next() {
            path.push(part);
            let last = parts.peek().is_none();
            let file = OpenOptions::new()
                .access_mode(if last { DELETE } else { READ_ATTRIBUTES })
                .share_mode(if last { SHARE_ALL } else { SHARE_READ_WRITE })
                .custom_flags(BACKUP_SEMANTICS | OPEN_REPARSE_POINT)
                .open(&path)?;
            let meta = file.metadata()?;
            if meta.file_attributes() & REPARSE_POINT != 0 || (!last && !meta.is_dir()) {
                return Err(invalid());
            }
            if last {
                let mut request = Rename {
                    flags: 0,
                    root: 0,
                    bytes: (name.len() * 2) as u32,
                    name: [0; MAXIMUM_NAME_BYTES],
                };
                for (dst, unit) in request.name.iter_mut().zip(name.encode_utf16()) {
                    *dst = unit;
                }
                return Ok(Self {
                    file,
                    request,
                    _parents: parents,
                });
            }
            parents.push(file);
        }
        Err(invalid())
    }

    /// Consume the source in one request. Return the exact NTSTATUS on
    /// failure. No replacement, implicit copy, unlink or second attempt.
    pub fn rename(self) -> Result<(), u32> {
        let mut status = IoStatus {
            status: 0,
            information: 0,
        };
        let bytes = offset_of!(Rename, name) as u32 + self.request.bytes;
        // SAFETY: we own this synchronous File through return. The kernel
        // gets a writable, aligned IO_STATUS_BLOCK and a live, aligned,
        // counted FILE_RENAME_INFORMATION. The validated ASCII leaf fits
        // the array. No pointer is retained on this synchronous handle.
        let rc = unsafe {
            NtSetInformationFile(
                self.file.as_raw_handle(),
                &mut status,
                &self.request,
                bytes,
                FILE_RENAME_INFORMATION,
            )
        };
        if rc != 0 {
            Err(rc as u32)
        } else if status.status as u32 != 0 {
            Err(status.status as u32)
        } else {
            Ok(())
        }
    }
}
