//! Random bytes from the operating system.
use std::io;
#[cfg(not(windows))]
use std::io::Read;

/// Fill the entire buffer or return the underlying open or read error.
#[cfg(not(windows))]
pub fn fill(bytes: &mut [u8]) -> io::Result<()> {
    std::fs::File::open("/dev/urandom")?.read_exact(bytes)
}

/// Fill the entire buffer from the Windows random source or return an error.
#[cfg(windows)]
pub fn fill(bytes: &mut [u8]) -> io::Result<()> {
    getrandom::getrandom(bytes).map_err(|error| match error.raw_os_error() {
        Some(code) => io::Error::from_raw_os_error(code),
        None => io::Error::other("OS random source unavailable"),
    })
}
