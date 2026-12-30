//! Current-user DPAPI for private native NFS controller records only.
#![allow(unsafe_code)]
use std::{ffi::c_void, io, ptr};

const CRYPTPROTECT_UI_FORBIDDEN: u32 = 1;

#[repr(C)]
struct Blob {
    len: u32,
    data: *mut u8,
}

impl Blob {
    fn input(bytes: &mut [u8]) -> io::Result<Self> {
        if bytes.is_empty() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(Self {
            len: bytes
                .len()
                .try_into()
                .map_err(|_| io::ErrorKind::InvalidInput)?,
            data: bytes.as_mut_ptr(),
        })
    }
}

#[link(name = "crypt32")]
unsafe extern "system" {
    fn CryptProtectData(
        input: *mut Blob,
        description: *const u16,
        entropy: *mut Blob,
        reserved: *mut c_void,
        prompt: *mut c_void,
        flags: u32,
        output: *mut Blob,
    ) -> i32;
    fn CryptUnprotectData(
        input: *mut Blob,
        description: *mut *mut u16,
        entropy: *mut Blob,
        reserved: *mut c_void,
        prompt: *mut c_void,
        flags: u32,
        output: *mut Blob,
    ) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LocalFree(memory: *mut c_void) -> *mut c_void;
}

/// Protect one credential for this logon identity. The scope belongs
/// to the validated Home, Workspace and type of record.
pub fn seal(record: Vec<u8>, scope: &[u8]) -> io::Result<Vec<u8>> {
    transform(record, scope, true)
}

/// Open one such record in the same scope. Always validate its fields
/// and authenticate the running peer before using the result.
pub fn open(record: Vec<u8>, scope: &[u8]) -> io::Result<Vec<u8>> {
    transform(record, scope, false)
}

fn transform(mut record: Vec<u8>, scope: &[u8], seal: bool) -> io::Result<Vec<u8>> {
    if scope.is_empty() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut context = b"LayerFS Windows NFS controller v1\0".to_vec();
    context.extend_from_slice(scope);
    let mut entropy = Blob::input(&mut context)?;
    let mut input = Blob::input(&mut record)?;
    let mut output = Blob {
        len: 0,
        data: ptr::null_mut(),
    };
    // SAFETY: the input and entropy buffers are distinct live allocations
    // of the reported lengths. DPAPI reads them synchronously. No description
    // or prompt is requested. Only the successful output is owned by us.
    let ok = unsafe {
        if seal {
            CryptProtectData(
                &mut input,
                ptr::null(),
                &mut entropy,
                ptr::null_mut(),
                ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &mut input,
                ptr::null_mut(),
                &mut entropy,
                ptr::null_mut(),
                ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        }
    };
    if seal {
        erase(&mut record);
    }
    if ok == 0 || output.data.is_null() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let len = output.len as usize;
    let result = if len == 0 || len > isize::MAX as usize {
        Err(io::ErrorKind::InvalidData.into())
    } else {
        // SAFETY: DPAPI returned one writable allocation of exactly this
        // many initialized bytes. No reference escapes past LocalFree.
        let bytes = unsafe { std::slice::from_raw_parts_mut(output.data, len) };
        let copy = bytes.to_vec();
        if !seal {
            erase(bytes);
        }
        Ok(copy)
    };
    // SAFETY: this is the original DPAPI output pointer, released once.
    if !unsafe { LocalFree(output.data.cast()) }.is_null() {
        return Err(io::ErrorKind::Other.into());
    }
    result
}

fn erase(bytes: &mut [u8]) {
    for byte in bytes {
        // SAFETY: a unique, aligned, writable byte of a live allocation.
        unsafe { ptr::write_volatile(byte, 0) };
    }
}
