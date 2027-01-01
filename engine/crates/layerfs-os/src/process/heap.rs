//! Keeping the heap of a serving process small (layerfs-project#352): the
//! glibc limits it is started with, and giving the heap back once it goes
//! quiet.
//!
//! A call's buffers are freed when it answers, but glibc keeps freed memory
//! in the arena that held it, and a daemon's or a worker's threads spread
//! those buffers over every arena: an idle daemon stayed at the peak of its
//! largest Commit (780 MiB measured, against 30 MiB fresh). Each call that
//! may have freed much is noted here ([`Quiet::note`]), and each pause of the
//! read-aheads behind a daemon's reads (layerfs-project#413). One watcher thread
//! waits until no note came for [`QUIET`], then asks the allocator once to
//! give every whole free page back ([`trim`]). Notes less than [`QUIET`]
//! apart trim at most once per [`LONGEST`]; notes further apart trim after
//! each one. It never delays an answer: the trim runs on its own thread.
//! Only a process of LayerFS's own starts it, and only where the allocator
//! can give memory back ([`TRIMS`](super::TRIMS)).
use super::trim;
use std::{
    io,
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

/// The fewest glibc arenas such a process is limited to.
pub const ARENAS: usize = 8;
/// A block this large or larger is mapped on its own.
const MAPPED: usize = 8 << 20;
/// Free memory at the end of an arena's heap goes back once it is this large.
const TRIMMED: usize = 512 << 10;
/// How many freed blocks of one size a thread keeps for its next requests.
const KEPT: usize = 16;

/// The `GLIBC_TUNABLES` of such a process: at most `arenas` arenas, a number
/// or the shell variable that holds it, and a fixed `mmap` threshold of
/// [`MAPPED`], so a block that large (an encode region the pool no longer
/// keeps) goes back to the machine when freed; left alone glibc raises the
/// threshold past such a block once one is freed and keeps every later one.
///
/// Setting that threshold also stops glibc from moving the trim threshold,
/// which stays at 128 KiB, less than the buffer of one 128 KiB read: where such
/// a buffer lies at the end of an arena's heap, each request gave its memory
/// back and faulted it in again, up to a third more instructions for reading a
/// changed file. Whether it lies there is chance, different for each daemon.
/// [`TRIMMED`] keeps it, and is the most an idle arena's heap keeps at its end.
///
/// And [`KEPT`] freed blocks of one size (up to 1 KiB) for each thread, where
/// glibc keeps seven: a change of an overlay asks for four blocks of 1 KiB for
/// each page it changes, SQLite's journal in memory, and frees them together,
/// 12 to 20 for a write of 4 KiB. Each one past the kept ones goes through the
/// arena. More of them save little more and cost memory: with 32, eight busy
/// Workspaces kept 7 MiB more than with seven.
pub fn allocator_limits(arenas: impl std::fmt::Display) -> String {
    format!(
        "glibc.malloc.arena_max={arenas}:glibc.malloc.mmap_threshold={MAPPED}:\
         glibc.malloc.trim_threshold={TRIMMED}:glibc.malloc.tcache_count={KEPT}"
    )
}

/// What sets glibc's limits from outside: a launcher's or the user's own.
const SET: [&str; 4] = [
    "GLIBC_TUNABLES",
    "MALLOC_ARENA_MAX",
    "MALLOC_MMAP_THRESHOLD_",
    "MALLOC_TRIM_THRESHOLD_",
];

/// Gives this process the limits of [`allocator_limits`] but [`KEPT`], which
/// glibc takes only from the environment. For the `layerfs` command: an import
/// into a PostgreSQL Store runs in it, and its freed buffers were most of its
/// peak (layerfs-project#544). Call it first in `main`: glibc allows it only
/// while no other thread uses the allocator. It does nothing where one of
/// [`SET`] is set, and where the allocator is not glibc's.
pub fn limit() {
    if SET.iter().all(|name| std::env::var_os(name).is_none()) {
        let processors = thread::available_parallelism().map_or(1, |n| n.get());
        super::trim::limit(processors.max(ARENAS), MAPPED, TRIMMED);
    }
}

/// How long nothing must be noted before the heap is trimmed.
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
    /// Notes that a call which may have freed much memory ended, or that a
    /// daemon's reads paused.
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
pub fn watch(quiet: Arc<Quiet>) -> io::Result<()> {
    thread::Builder::new()
        .name("layerfs-trim".into())
        .spawn(move || run(&quiet, QUIET, LONGEST, trim))
        .map(drop)
}

/// Each time the count moves: waits until it stays still for `still`, or
/// `longest` passed since it first moved, then calls `trim` once. Returns
/// only when the count is poisoned.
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
