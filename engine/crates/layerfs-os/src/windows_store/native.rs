//! The NTFS Store and Workspace Win32 boundary. All handles are local,
//! synchronous files opened by the parent module. The token pseudo-handle
//! is used only for the current process's TokenUser query.
#![allow(unsafe_code)]

use super::{invalid, FileId};
use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::mem::size_of_val;
use std::os::windows::io::AsRawHandle;
use std::ptr::null_mut;

#[repr(C)]
#[derive(Default)]
struct FileInformation {
    attributes: u32,
    times: [u32; 6],
    volume: u32,
    size_high: u32,
    size_low: u32,
    links: u32,
    index_high: u32,
    index_low: u32,
}

// OVERLAPPED uses two ULONG_PTRs, a union and a HANDLE. These files
// never use FILE_FLAG_OVERLAPPED. The structure lives through the call.
#[repr(C)]
struct Position {
    internal: usize,
    count: usize,
    low: u32,
    high: u32,
    event: *mut c_void,
}

type Handle = *mut c_void;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetDriveTypeW(root: *const u16) -> u32;
    fn GetVolumeInformationByHandleW(
        file: Handle,
        name: *mut u16,
        name_length: u32,
        serial: *mut u32,
        max: *mut u32,
        flags: *mut u32,
        format: *mut u16,
        count: u32,
    ) -> i32;
    fn GetFinalPathNameByHandleW(file: Handle, target: *mut u16, count: u32, flags: u32) -> u32;
    fn GetFileInformationByHandle(file: Handle, facts: *mut FileInformation) -> i32;
    fn SetFileInformationByHandle(file: Handle, class: i32, info: *const u8, size: u32) -> i32;
    fn LockFileEx(
        file: Handle,
        flags: u32,
        reserved: u32,
        bytes: u32,
        high: u32,
        pos: *mut Position,
    ) -> i32;
    fn UnlockFileEx(file: Handle, reserved: u32, bytes: u32, high: u32, pos: *mut Position) -> i32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn GetKernelObjectSecurity(
        file: Handle,
        query: u32,
        buffer: *mut c_void,
        length: u32,
        used: *mut u32,
    ) -> i32;
    fn GetTokenInformation(
        token: Handle,
        class: u32,
        buffer: *mut c_void,
        length: u32,
        used: *mut u32,
    ) -> i32;
}

fn check(result: i32) -> io::Result<()> {
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(super) fn fixed(letter: u8) -> bool {
    let root = [u16::from(letter), 58, 92, 0];
    // SAFETY: a NUL-terminated drive root, valid through the synchronous query.
    unsafe { GetDriveTypeW(root.as_ptr()) == 3 }
}

pub(super) fn ntfs(file: &File) -> io::Result<()> {
    let mut name = [0u16; 32];
    // SAFETY: borrowed live handle, all optional outputs null, counted buffer in WCHARs.
    check(unsafe {
        GetVolumeInformationByHandleW(
            file.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            null_mut(),
            name.as_mut_ptr(),
            name.len() as u32,
        )
    })?;
    if !name.starts_with(&[78, 84, 70, 83, 0]) {
        return Err(invalid());
    }
    Ok(())
}

pub(super) fn volume_path(file: &File, capacity: usize) -> io::Result<String> {
    const VOLUME_NAME_GUID: u32 = 1;
    let mut name = vec![0u16; capacity];
    let count = u32::try_from(capacity).map_err(|_| invalid())?;
    // SAFETY: the count describes the entire writable UTF-16 buffer. Reject
    // a required length instead of reissuing the query.
    let used = unsafe {
        GetFinalPathNameByHandleW(
            file.as_raw_handle(),
            name.as_mut_ptr(),
            count,
            VOLUME_NAME_GUID,
        )
    };
    if used == 0 {
        return Err(io::Error::last_os_error());
    }
    if used >= count {
        return Err(invalid());
    }
    String::from_utf16(&name[..used as usize]).map_err(|_| invalid())
}

pub(super) fn identity(file: &File, directory: bool) -> io::Result<FileId> {
    let mut info = FileInformation::default();
    // SAFETY: the output matches BY_HANDLE_FILE_INFORMATION, with three
    // FILETIMEs of two DWORDs each. No pointer survives this call.
    check(unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) })?;
    const REPARSE: u32 = 0x400;
    const DIRECTORY: u32 = 0x10;
    if info.attributes & REPARSE != 0
        || (info.attributes & DIRECTORY != 0) != directory
        || (!directory && info.links != 1)
    {
        return Err(invalid());
    }
    Ok(FileId {
        volume: info.volume,
        index: (u64::from(info.index_high) << 32) | u64::from(info.index_low),
    })
}

/// Only for the verified exclusive handle after Workspace close.
pub(super) fn dispose(file: &File) -> io::Result<()> {
    const FILE_DISPOSITION_INFO: i32 = 4;
    let delete: u8 = 1;
    // SAFETY: FileDispositionInfo takes one BOOLEAN. Both its one-byte
    // input and the borrowed synchronous DELETE handle stay live throughout.
    check(unsafe {
        SetFileInformationByHandle(file.as_raw_handle(), FILE_DISPOSITION_INFO, &delete, 1)
    })
}

// The self-relative descriptor uses DWORD-aligned offsets. Its ACL is
// limited to a USHORT length and the selected owner is one SID.
pub(super) fn security(file: &File) -> io::Result<Vec<u8>> {
    const OWNER_AND_DACL: u32 = 1 | 4;
    let mut buffer = vec![0u32; 16_416];
    let mut used = 0;
    // SAFETY: DWORD-aligned, initialized storage with capacity expressed in bytes.
    check(unsafe {
        GetKernelObjectSecurity(
            file.as_raw_handle(),
            OWNER_AND_DACL,
            buffer.as_mut_ptr().cast(),
            size_of_val(buffer.as_slice()) as u32,
            &mut used,
        )
    })?;
    if used as usize > size_of_val(buffer.as_slice()) {
        return Err(invalid());
    }
    Ok(buffer
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .take(used as usize)
        .collect())
}

pub(super) fn user() -> io::Result<Vec<u8>> {
    // GetCurrentProcessToken() from processthreadsapi.h. Query only.
    let current = (-4isize) as Handle;
    let mut buffer = [0usize; 32];
    let mut used = 0;
    // SAFETY: aligned TOKEN_USER plus space for a maximum-length SID.
    // The pointer in SID_AND_ATTRIBUTES is converted to a checked offset
    // into the returned bytes, never dereferenced.
    check(unsafe {
        GetTokenInformation(
            current,
            1,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32,
            &mut used,
        )
    })?;
    let offset = buffer[0]
        .checked_sub(buffer.as_ptr() as usize)
        .ok_or_else(invalid)?;
    if used as usize > size_of_val(&buffer) || offset >= used as usize {
        return Err(invalid());
    }
    Ok(buffer
        .into_iter()
        .flat_map(usize::to_ne_bytes)
        .take(used as usize)
        .skip(offset)
        .collect())
}

pub(super) enum Action {
    Acquire { wait: bool },
    Release,
}

pub(super) fn lane(file: &File, action: Action) -> io::Result<()> {
    // A single reserved byte at 2^60. Outside all SQLite pages and
    // the SQLite VFS byte locks. LockFileEx never extends the file.
    let mut pos = Position {
        internal: 0,
        count: 0,
        low: 0,
        high: 1 << 28,
        event: null_mut(),
    };
    const EXCLUSIVE: u32 = 2;
    const FAIL_IMMEDIATELY: u32 = 1;
    let raw = file.as_raw_handle();
    // SAFETY: a synchronous handle, a single fixed range and a properly
    // initialized OVERLAPPED. Both calls finish before pos goes away.
    check(unsafe {
        match action {
            Action::Acquire { wait } => LockFileEx(
                raw,
                EXCLUSIVE | if wait { 0 } else { FAIL_IMMEDIATELY },
                0,
                1,
                0,
                &mut pos,
            ),
            Action::Release => UnlockFileEx(raw, 0, 1, 0, &mut pos),
        }
    })
}
