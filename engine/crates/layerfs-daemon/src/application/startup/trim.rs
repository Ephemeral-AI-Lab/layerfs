//! Giving the heap back once the daemon goes quiet (layerfs-project#352).
//!
//! A Commit's buffers are freed when it answers, but glibc keeps freed
//! memory in the arena that held it, and the daemon's connection and Commit
//! threads spread those buffers over every arena: an idle daemon stayed at
//! the peak of its largest Commit (780 MiB measured, against 30 MiB fresh).
//! Each Commit answered and each unmount is noted here ([`Quiet::note`]),
//! and each pause of the read-aheads behind the reads (layerfs-project#413).
//! One watcher thread waits until no note came for [`QUIET`], then asks the
//! allocator once to give every whole free page back
//! ([`layerfs_os::process::trim`]). Notes less than [`QUIET`] apart trim
//! at most once per [`LONGEST`]; notes further apart trim after each one.
//! It never delays an answer: the trim runs on its own thread. Only the
//! daemon process starts it, and only where the allocator can give memory
//! back ([`layerfs_os::process::TRIMS`]).
use std::{
    io,
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

/// How long nothing must be noted before the heap is trimmed.
pub(crate) const QUIET: Duration = Duration::from_secs(2);
/// The longest a trim waits after the first note, however busy the daemon.
pub(crate) const LONGEST: Duration = Duration::from_secs(10);

/// A count of the work after which freed memory may be given back.
#[derive(Debug, Default)]
pub struct Quiet {
    count: Mutex<u64>,
    moved: Condvar,
}

impl Quiet {
    /// Notes a Commit answered, a Workspace unmounted or its reads paused.
    pub fn note(&self) {
        if let Ok(mut count) = self.count.lock() {
            *count = count.wrapping_add(1);
            self.moved.notify_all();
        }
    }
    fn count(&self) -> Option<u64> {
        self.count.lock().ok().map(|count| *count)
    }
    /// Sleeps until the count is no longer `seen`; the new count, `None`
    /// when poisoned.
    fn wait_moved(&self, seen: u64) -> Option<u64> {
        let count = self.count.lock().ok()?;
        let count = self.moved.wait_while(count, |count| *count == seen).ok()?;
        Some(*count)
    }
    /// Sleeps until the count is no longer `seen` or `wait` passed: the new
    /// count when it moved, `Some(seen)` when it did not, `None` when
    /// poisoned.
    fn moved(&self, seen: u64, wait: Duration) -> Option<u64> {
        let count = self.count.lock().ok()?;
        let (count, _) = self
            .moved
            .wait_timeout_while(count, wait, |count| *count == seen)
            .ok()?;
        Some(*count)
    }
}

/// Starts the one watcher thread; it ends only with the process, or when
/// its count is poisoned.
pub(super) fn watch(quiet: Arc<Quiet>) -> io::Result<()> {
    thread::Builder::new()
        .name("layerfs-trim".into())
        .spawn(move || run(&quiet, QUIET, LONGEST, layerfs_os::process::trim))
        .map(drop)
}

/// Each time the count moves: waits until it stays still for `still`, or
/// `longest` passed since it first moved, then calls `trim` once. Returns
/// only when the count is poisoned. Tests reach it through
/// `application::internals`.
pub fn run(quiet: &Quiet, still: Duration, longest: Duration, trim: impl Fn() -> bool) {
    let Some(mut seen) = quiet.count() else {
        return;
    };
    loop {
        let Some(now) = quiet.wait_moved(seen) else {
            return;
        };
        seen = now;
        let first = Instant::now();
        loop {
            let left = longest.saturating_sub(first.elapsed());
            if left.is_zero() {
                break;
            }
            match quiet.moved(seen, still.min(left)) {
                None => return,
                Some(now) if now == seen => break,
                Some(now) => seen = now,
            }
        }
        trim();
    }
}
