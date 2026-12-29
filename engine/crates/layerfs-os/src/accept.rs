//! Listener errors shared by the daemon and worker servers.
use std::io;

/// Return the name of a transient accept error, or None for a fatal error.
#[cfg(unix)]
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

/// Classify an interrupted or resource-limited Winsock accept before admission.
#[cfg(windows)]
pub fn passing(error: &io::Error) -> Option<&'static str> {
    // Winsock accept can exhaust per-process descriptors or system
    // buffers without invalidating this listener. No call was admitted.
    match error.raw_os_error() {
        Some(10024) => return Some("WSAEMFILE"),
        Some(10055) => return Some("WSAENOBUFS"),
        _ => {}
    }
    match error.kind() {
        // Winsock can report a peer reset while the connection is still
        // queued. No request was admitted and the listener remains valid.
        io::ErrorKind::ConnectionReset => Some("ConnectionReset"),
        io::ErrorKind::ConnectionAborted => Some("ConnectionAborted"),
        io::ErrorKind::Interrupted => Some("Interrupted"),
        _ => None,
    }
}
