//! Idle codec regions, kept for the next Save or read (F-043).
//!
//! Each Save used to allocate and zero its own 16 MiB encode region (and its
//! 1 MiB decode region) and free them at the end. glibc then kept a freed
//! region in the allocator arena of the thread that ran it, so a process
//! making Commits on a thread pool held about one region per thread arena:
//! 1.2 GB measured in the SDK runner. A Save's regions are kept plain, without
//! a zstd context. A read's region is kept with its decoder: a read of one
//! small file would else spend more on starting a decoder than on decoding.
//!
//! Save pools shrink to one idle region after a burst (F-043). The read
//! pool keeps initialized decoders across bursts, up to one per available
//! CPU: simultaneous small reads need not fault fresh 1 MiB arenas and
//! initialize decoder contexts again. Neither policy preallocates regions.
use std::sync::{Mutex, MutexGuard, PoisonError};

/// CPUs this process may use, asked once: on Linux each question reads the
/// scheduler's affinity and the cgroup's limits from files, for every read.
static PROCESSORS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();

/// Idle regions of one kind and the number lent out.
pub struct RegionPool<R = Vec<u64>> {
    state: Mutex<Regions<R>>,
    retention: Retention,
}

enum Retention {
    WhileBorrowed,
    AcrossReadBursts,
}

struct Regions<R> {
    idle: Vec<R>,
    lent: usize,
}

impl<R> RegionPool<R> {
    /// An empty pool.
    pub const fn new() -> Self {
        Self::empty(Retention::WhileBorrowed)
    }

    const fn empty(retention: Retention) -> Self {
        Self {
            state: Mutex::new(Regions {
                idle: Vec::new(),
                lent: 0,
            }),
            retention,
        }
    }

    fn regions(&self) -> MutexGuard<'_, Regions<R>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Counts one more user and gives it an idle region if there is one.
    /// Every call is matched by one [`Self::give_back`], whatever the user
    /// ended up holding.
    pub fn borrow(&self) -> Option<R> {
        let mut regions = self.regions();
        regions.lent += 1;
        regions.idle.pop()
    }

    /// Ends one use. `region` is the user's region, `None` when it never held
    /// one. Regions past the bound are freed, outside the lock.
    pub fn give_back(&self, region: Option<R>) {
        let processors =
            *PROCESSORS.get_or_init(|| std::thread::available_parallelism().map_or(1, usize::from));
        let surplus = {
            let mut regions = self.regions();
            regions.lent = regions.lent.saturating_sub(1);
            regions.idle.extend(region);
            let bound = match self.retention {
                Retention::WhileBorrowed => regions.lent.clamp(1, processors),
                Retention::AcrossReadBursts => processors,
            };
            let keep = bound.min(regions.idle.len());
            regions.idle.split_off(keep)
        };
        drop(surplus);
    }

    /// Regions idle now.
    pub fn idle(&self) -> usize {
        self.regions().idle.len()
    }
}

impl RegionPool<super::codec::DecompressionWorkspace> {
    /// Only reads keep initialized decoders across bursts; Saves use plain regions.
    pub const fn for_reads() -> Self {
        Self::empty(Retention::AcrossReadBursts)
    }
}

impl<R> Default for RegionPool<R> {
    fn default() -> Self {
        Self::new()
    }
}
