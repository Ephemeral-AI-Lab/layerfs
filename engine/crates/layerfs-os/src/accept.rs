//! Listener errors shared by the daemon and worker servers.
use std::io;

/// Return the name of a transient accept error, or None for a fatal error.
pub fn passing(error: &io::Error) -> Option<&'static str> {
    use nix::libc::{ECONNABORTED, EINTR, EMFILE, ENFILE, ENOBUFS, ENOMEM};
    match error.raw_os_error()? {
        EMFILE => Some("EMFILE"),
        ENFILE => Some("ENFILE"),
        ENOBUFS => Some("ENOBUFS"),
        ENOMEM => Some("ENOMEM"),
        ECONNABORTED => Some("ECONNABORTED"),
        EINTR => Some("EINTR"),
        _ => None,
    }
}
