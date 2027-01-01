//! The daemon's logging policy for transient accept errors.
use std::io;
use std::time::{Duration, Instant};

/// Between an `accept` failure the daemon passes over and the next `accept`.
pub(super) const PAUSE: Duration = Duration::from_millis(50);
/// The least time between two log lines of one kind of failure.
const LOG_EVERY: Duration = Duration::from_secs(10);

pub(super) use layerfs_os::accept::passing;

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
