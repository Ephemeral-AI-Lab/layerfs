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
//! The idle regions are bounded by what is in use now, not by the CPU count:
//! a returned region is kept only while no more regions are idle than are
//! still lent out, and one is always kept. A process that saves or reads one
//! at a time reuses that one region; overlapping work keeps up to one spare
//! per user; when the last user returns, a single region stays. There is
//! never more than one idle region per available CPU.
use std::sync::{Mutex, MutexGuard, PoisonError};

/// CPUs this process may use, asked once: on Linux each question reads the
/// scheduler's affinity and the cgroup's limits from files, for every read.
static PROCESSORS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();

/// Retention policy for an idle [`RegionPool`].
pub trait RegionRetention {
    /// Whether idle entries survive quiescence up to the CPU bound rather than
    /// shrinking to `lent.clamp(1, processors)`.
    const KEEP_UP_TO_CPUS: bool;
}

impl RegionRetention for Vec<u64> {
    const KEEP_UP_TO_CPUS: bool = false;
}

impl RegionRetention for crate::encoding::DecompressionWorkspace {
    const KEEP_UP_TO_CPUS: bool = true;
}

/// Idle regions of one kind and the number lent out.
pub struct RegionPool<R = Vec<u64>>(Mutex<Regions<R>>);

struct Regions<R> {
    idle: Vec<R>,
    lent: usize,
}

impl<R> RegionPool<R> {
    /// An empty pool.
    pub const fn new() -> Self {
        Self(Mutex::new(Regions {
            idle: Vec::new(),
            lent: 0,
        }))
    }

    fn regions(&self) -> MutexGuard<'_, Regions<R>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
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
    pub fn give_back(&self, region: Option<R>)
    where
        R: RegionRetention,
    {
        let processors =
            *PROCESSORS.get_or_init(|| std::thread::available_parallelism().map_or(1, usize::from));
        let surplus = {
            let mut regions = self.regions();
            regions.lent = regions.lent.saturating_sub(1);
            regions.idle.extend(region);
            let bound = if R::KEEP_UP_TO_CPUS {
                processors
            } else {
                regions.lent.clamp(1, processors)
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

impl<R> Default for RegionPool<R> {
    fn default() -> Self {
        Self::new()
    }
}
