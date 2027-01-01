//! Random bytes from the operating system.
use std::io::{self, Read};

/// Fill the entire buffer or return the underlying open or read error.
pub fn fill(bytes: &mut [u8]) -> io::Result<()> {
    std::fs::File::open("/dev/urandom")?.read_exact(bytes)
}
