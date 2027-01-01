//! Keeping the heap of a serving process small (layerfs-project#352): the
//! glibc limits it is started with, and giving unused pages back to the kernel.
//!
//! A call's buffers are freed when it answers, but glibc keeps freed memory
//! in the arena that held it, and a daemon's or a worker's threads spread
//! those buffers over every arena: an idle daemon stayed at the peak of its
//! largest Commit. One watcher returns whole free pages after
//! a daemon Commit reply. Commits in a burst share a trim per quiet interval.
//! Other notes wait for quiet or the longest wait. The watcher never holds
//! the notification lock while trimming. Only LayerFS-owned processes start
//! it, and only where the allocator can give memory back ([`super::TRIMS`]).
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

/// Quiet interval for ordinary notes and minimum spacing after a trim.
const QUIET: Duration = Duration::from_secs(2);
/// The longest a trim waits after the first note, however busy the process.
const LONGEST: Duration = Duration::from_secs(10);

/// Pending work for the allocator watcher. A Commit takes precedence over
/// ordinary activity, including when both arrive before the watcher starts.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Pending {
    #[default]
    Idle,
    Ordinary,
    Commit,
}

/// Coalesces requests for the process allocator watcher.
#[derive(Debug, Default)]
pub struct Quiet {
    pending: Mutex<Pending>,
    moved: Condvar,
}

impl Quiet {
    /// A worker call ended, the daemon detached a mount, or reads paused.
    pub fn note(&self) {
        self.notify(Pending::Ordinary);
    }

    /// A daemon Commit answered. Wake the watcher without waiting for quiet.
    pub fn after_commit(&self) {
        self.notify(Pending::Commit);
    }

    fn notify(&self, work: Pending) {
        if let Ok(mut pending) = self.pending.lock() {
            *pending = work.max(*pending);
            self.moved.notify_one();
        }
    }

    fn take(&self, timeout: Option<Duration>) -> Option<Pending> {
        let pending = self.pending.lock().ok()?;
        let idle = |work: &mut Pending| *work == Pending::Idle;
        let mut work = match timeout {
            None => self.moved.wait_while(pending, idle).ok()?,
            Some(wait) => self.moved.wait_timeout_while(pending, wait, idle).ok()?.0,
        };
        Some(std::mem::take(&mut *work))
    }
}

/// Starts the one watcher thread; it ends only with the process, or when
/// its lock is poisoned.
pub fn watch(quiet: Arc<Quiet>) -> io::Result<()> {
    thread::Builder::new()
        .name("layerfs-trim".into())
        .spawn(move || run(&quiet, QUIET, LONGEST, trim))
        .map(drop)
}

/// Commits skip the quiet wait. During a burst, one trailing request
/// survives until the cooldown ends even if no further notes arrive.
pub fn run(quiet: &Quiet, still: Duration, longest: Duration, trim: impl Fn() -> bool) {
    let mut last_trim: Option<Instant> = None;
    while let Some(mut work) = quiet.take(None) {
        let first = Instant::now();
        loop {
            let wait = match (work, last_trim) {
                (Pending::Commit, None) => break,
                (Pending::Commit, Some(last)) => still.saturating_sub(last.elapsed()),
                _ => still,
            }
            .min(longest.saturating_sub(first.elapsed()));
            if wait.is_zero() {
                break;
            }
            match quiet.take(Some(wait)) {
                None => return,
                Some(Pending::Idle) => break,
                Some(next) => work = work.max(next),
            }
        }
        trim();
        last_trim = Some(Instant::now());
    }
}
