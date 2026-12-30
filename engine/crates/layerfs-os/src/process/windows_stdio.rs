//! Keep the independent CLI's inherited standard handles out of its
//! Windows service or one-shot lost-client observer. Each uses its own pipes.
//! Never call this from an embedding library or the service itself.
#![allow(unsafe_code)]
use std::io;
use std::os::windows::io::{AsRawHandle, RawHandle};

const HANDLE_FLAG_INHERIT: u32 = 1;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetHandleInformation(handle: RawHandle, mask: u32, flags: u32) -> i32;
}

/// Clear inheritance on this CLI process's own standard handles before
/// a local mount or a lost-client handoff after a confirmed release.
/// A missing standard stream has no handle to inherit.
/// This neither closes a stream nor changes the parent's handle table.
pub fn isolate_cli_stdio() -> io::Result<()> {
    for handle in [
        io::stdin().as_raw_handle(),
        io::stdout().as_raw_handle(),
        io::stderr().as_raw_handle(),
    ] {
        if handle.is_null() || handle as isize == -1 {
            continue;
        }
        // SAFETY: these are the standard handles of the one-shot CLI,
        // before it launches a child. The system checks each handle.
        // Only the inheritance bit is selected and its new value is zero.
        if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}
