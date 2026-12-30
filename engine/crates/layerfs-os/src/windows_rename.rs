//! One synchronous, non-replacing leaf rename on a Windows Client for NFS
//! handle. Only the caller that received the private UNC mount reply can
//! select the source. The request contains no destination path or root handle.
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io;
use std::mem::offset_of;
use std::net::Ipv4Addr;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;

use crate::windows_nfs::{component, invalid, open, MAXIMUM_NAME_BYTES};

const DELETE: u32 = 0x0001_0000;
const SHARE_ALL: u32 = 7;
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
        let mut options = OpenOptions::new();
        options.access_mode(DELETE).share_mode(SHARE_ALL);
        let (file, parents) = open(host, share, relative, &mut options)?;
        let mut request = Rename {
            flags: 0,
            root: 0,
            bytes: (name.len() * 2) as u32,
            name: [0; MAXIMUM_NAME_BYTES],
        };
        for (dst, unit) in request.name.iter_mut().zip(name.encode_utf16()) {
            *dst = unit;
        }
        Ok(Self {
            file,
            request,
            _parents: parents,
        })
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
