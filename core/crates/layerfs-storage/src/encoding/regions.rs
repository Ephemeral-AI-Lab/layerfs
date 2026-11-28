//! Idle codec regions, kept for the next Save or read (F-043).
//!
//! Each Save used to allocate and zero its own 16 MiB encode region (and its
//! 1 MiB decode region) and free them at the end. glibc then kept a freed
//! region in the allocator arena of the thread that ran it, so a process
//! making Commits on a thread pool held about one region per thread arena:
//! 1.2 GB measured in the SDK runner. Only plain regions are kept, never a
//! zstd context.
//!
//! The idle regions are bounded by what is in use now, not by the CPU count:
//! a returned region is kept only while no more regions are idle than are
//! still lent out, and one is always kept. A process that saves or reads one
//! at a time reuses that one region; overlapping work keeps up to one spare
//! per user; when the last user returns, a single region stays. There is
//! never more than one idle region per available CPU.
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Idle regions of one kind and the number lent out.
pub struct RegionPool(Mutex<Regions>);

struct Regions {
    idle: Vec<Vec<u64>>,
    lent: usize,
}

impl RegionPool {
    /// An empty pool.
    pub const fn new() -> Self {
        Self(Mutex::new(Regions {
            idle: Vec::new(),
            lent: 0,
        }))
    }

    fn regions(&self) -> MutexGuard<'_, Regions> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Counts one more user and gives it an idle region if there is one.
    /// Every call is matched by one [`Self::give_back`], whatever the user
    /// ended up holding.
    pub fn borrow(&self) -> Option<Vec<u64>> {
        let mut regions = self.regions();
        regions.lent += 1;
        regions.idle.pop()
    }

    /// Ends one use. `region` is the user's region, `None` when it never held
    /// one. Regions past the bound are freed, outside the lock.
    pub fn give_back(&self, region: Option<Vec<u64>>) {
        let processors = std::thread::available_parallelism().map_or(1, usize::from);
        let surplus = {
            let mut regions = self.regions();
            regions.lent = regions.lent.saturating_sub(1);
            regions.idle.extend(region);
            let bound = regions.lent.clamp(1, processors);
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

impl Default for RegionPool {
    fn default() -> Self {
        Self::new()
    }
}
