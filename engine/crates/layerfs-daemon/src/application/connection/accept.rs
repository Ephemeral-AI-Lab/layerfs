//! What the accept loop outlives: which `accept` failures say nothing about
//! the listener, and how often each is logged. The machine worker's accept
//! loop (`layerfs-machine` `route/accept.rs`, called by `layerfs-api`
//! `worker/serve.rs`) follows the same rules; this crate cannot depend on
//! either, so the rules are kept here in step with them.
use std::io;
use std::time::{Duration, Instant};

/// Between an `accept` failure the daemon passes over and the next `accept`.
pub(super) const PAUSE: Duration = Duration::from_millis(50);
/// The least time between two log lines of one kind of failure.
const LOG_EVERY: Duration = Duration::from_secs(10);

/// The name of an `accept` failure that says nothing about the listener: the
/// process or the system is out of descriptors, buffers or memory, or the
/// peer gave up before it was accepted. `None` for every other failure
/// (`EBADF`, `EINVAL`, `ENOTSOCK`: the listener is not one), which ends the
/// accept loop and the daemon.
#[cfg(unix)]
pub(super) fn passing(error: &io::Error) -> Option<&'static str> {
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

#[cfg(windows)]
pub(super) fn passing(error: &io::Error) -> Option<&'static str> {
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

/// The line the daemon logs when its listener became unusable.
pub(super) fn fatal(error: &io::Error) -> String {
    format!("accept failed ({error}); the listener is unusable, the daemon stops")
}

/// One line of a failure the daemon passes over; after quieter ones, it says
/// how many of its kind went unlogged since its last line.
fn passed(kind: &'static str, error: &io::Error, more: u64) -> String {
    let unlogged = match more {
        0 => String::new(),
        more => format!("; {more} more since this was last logged"),
    };
    format!("accept failed ({kind}: {error}); still serving{unlogged}")
}

/// When each kind of passing failure was last logged, and how many were not.
pub(super) struct Limited {
    /// Each kind's last line and how many went unlogged since.
    kinds: Vec<(&'static str, Instant, u64)>,
}

impl Limited {
    pub(super) fn new() -> Self {
        Self { kinds: Vec::new() }
    }

    /// The line for a failure of `kind`, when this one is logged: at most one
    /// line of a kind in `LOG_EVERY`. `None` for a failure that soon after
    /// the last line of its kind.
    pub(super) fn passed(&mut self, kind: &'static str, error: &io::Error) -> Option<String> {
        let now = Instant::now();
        let (_, at, unlogged) = match self.kinds.iter_mut().position(|(known, ..)| *known == kind) {
            Some(at) => &mut self.kinds[at],
            None => {
                self.kinds.push((kind, now, 0));
                return Some(passed(kind, error, 0));
            }
        };
        if now.duration_since(*at) < LOG_EVERY {
            *unlogged += 1;
            return None;
        }
        *at = now;
        Some(passed(kind, error, std::mem::take(unlogged)))
    }
}
