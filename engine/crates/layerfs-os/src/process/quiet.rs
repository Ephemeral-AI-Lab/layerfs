//! When freed heap memory goes back to the kernel (layerfs-project#352,
//! #1458). glibc keeps what a thread freed in the arena that held it, so a
//! long-running process (a Workspace daemon, a machine's worker) stays near
//! the peak of its largest burst. Such a process notes the work that freed
//! memory ([`Quiet::note`]). One watcher thread waits until no note came for
//! [`QUIET`], then asks the allocator once to give every whole free page
//! back ([`trim`]). Notes less than [`QUIET`] apart trim at most once per
//! [`LONGEST`]; notes further apart trim after each one. It never delays an
//! answer: the trim runs on its own thread. Only a process that starts it
//! ([`trim_when_quiet`]) trims, and only where the allocator can give memory
//! back ([`TRIMS`]).
use super::{trim, TRIMS};
use std::{
    io,
    ops::Deref,
    sync::{Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

/// The glibc settings (in `GLIBC_TUNABLES`, read only as a process starts) of
/// a machine's worker (#1458). A block of 8 MiB or larger (an encode region)
/// is mapped on its own and goes back to the machine when freed: left alone
/// glibc raises that threshold, and with it how much free memory an arena
/// keeps at its top, past such a block once one is freed, and `malloc_trim`
/// leaves the tops of all arenas but the main one. Setting it also fixes the trim threshold at 128 KiB, so
/// each small call gave its memory back and the next one faulted it in again:
/// an arena keeps up to 4 MiB at its top instead.
pub const WORKER_HEAP: &str =
    "glibc.malloc.mmap_threshold=8388608:glibc.malloc.trim_threshold=4194304";

/// How long no note must come before the heap is trimmed.
const QUIET: Duration = Duration::from_secs(2);
/// The longest a trim waits after the first note, however busy the process.
const LONGEST: Duration = Duration::from_secs(10);

/// A count of the work after which freed memory may be given back.
#[derive(Debug, Default)]
pub struct Quiet {
    count: Mutex<u64>,
    moved: Condvar,
}

impl Quiet {
    /// Nothing noted yet.
    pub const fn new() -> Self {
        Self {
            count: Mutex::new(0),
            moved: Condvar::new(),
        }
    }
    /// Notes work that ended and freed memory.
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

/// Starts this process's one watcher thread, `layerfs-trim`; it ends only
/// with the process, or when its count is poisoned. Starts nothing where
/// [`TRIMS`] is false.
pub fn trim_when_quiet(quiet: impl Deref<Target = Quiet> + Send + 'static) -> io::Result<()> {
    if !TRIMS {
        return Ok(());
    }
    thread::Builder::new()
        .name("layerfs-trim".into())
        .spawn(move || trim_after_quiet(&quiet, QUIET, LONGEST, trim))
        .map(drop)
}

/// Each time the count moves: waits until it stays still for `still`, or
/// `longest` passed since it first moved, then calls `trim` once. Returns
/// only when the count is poisoned. [`trim_when_quiet`]'s loop, public for
/// the tests.
pub fn trim_after_quiet(
    quiet: &Quiet,
    still: Duration,
    longest: Duration,
    trim: impl Fn() -> bool,
) {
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
