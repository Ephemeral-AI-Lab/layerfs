//! A single read-only DOS device lookup in the caller's Windows logon.
#![allow(unsafe_code)]
use std::{ffi::OsString, io, os::windows::ffi::OsStringExt};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn QueryDosDeviceW(name: *const u16, target: *mut u16, capacity: u32) -> u32;
}

/// Query only an eligible, uppercase drive. Only ERROR_FILE_NOT_FOUND proves
/// absence. An unreadable or truncated result cannot establish an empty slot.
pub fn target(letter: u8) -> io::Result<Option<OsString>> {
    if !(b'D'..=b'Z').contains(&letter) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid drive letter",
        ));
    }
    let name = [u16::from(letter), u16::from(b':'), 0];
    let mut buf = vec![0u16; 32768];
    // SAFETY: name is a non-null, terminated UTF-16 drive designator. buf
    // is a distinct live allocation with capacity given in WCHARs. The
    // synchronous call retains neither pointer.
    let written = unsafe { QueryDosDeviceW(name.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    if written == 0 {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(2) => Ok(None), // ERROR_FILE_NOT_FOUND
            _ => Err(error),
        };
    }
    // Only the first string names the current target. Prior mappings can
    // still follow in the same multi-string and can never prove ownership.
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid drive mapping");
    let data = buf.get(..written as usize).ok_or_else(invalid)?;
    let end = data
        .iter()
        .position(|&unit| unit == 0)
        .filter(|&n| n != 0)
        .ok_or_else(invalid)?;
    Ok(Some(OsString::from_wide(&data[..end])))
}
