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
//! A Save pool is bounded by what is in use now: a returned region is kept
//! only while no more regions are idle than are still lent out, and one is
//! always kept, so overlapping work keeps up to one spare per user and a
//! single region stays once the last user returns (F-043).
//!
//! A read decoder pool is kept across idle gaps instead of shrinking to one:
//! starting a zstd decoder costs more than decoding the small file it reads,
//! so a burst of concurrent reads leaves its initialized decoders idle for
//! the next burst rather than tearing them down. It is bounded by
//! `min(processors, READ_POOL_CAP)` idle decoders: a read burst wider than a
//! handful of small files at once is rare, and the cap keeps idle memory at
//! most [`DECODE_WORKSPACE_BYTES`] times [`READ_POOL_CAP`] (8 MiB at the
//! default) on every machine, instead of growing with the CPU count to 256
//! MiB on a 256-CPU host. On a host with fewer than [`READ_POOL_CAP`] CPUs the
//! bound is simply the CPU count. A burst wider than the bound rebuilds its
//! extra decoders on the next burst; that is the rare case the cap trades
//! away. At [`DECODE_WORKSPACE_BYTES`] (1 MiB) per region the pool holds at
//! most 8 MiB idle, resident only after a burst that wide ran.
use std::sync::{Mutex, MutexGuard, PoisonError};

/// The upper bound on read decoders a pool keeps idle across gaps, applied as
/// `min(processors, READ_POOL_CAP)`. A read burst wider than this is rare;
/// capping here keeps idle memory at most 8 MiB (at the default region size)
/// instead of growing with the CPU count.
pub const READ_POOL_CAP: usize = 8;

/// CPUs this process may use, asked once for the Save pools: on Linux each
/// question reads the scheduler's affinity and the cgroup's limits from
/// files. The read pool does not use it; its cap is the fixed [`READ_POOL_CAP`].
static PROCESSORS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();

/// Retention policy for an idle [`RegionPool`].
pub trait RegionRetention {
    /// Whether idle entries survive quiescence up to `min(processors,
    /// READ_POOL_CAP)` rather than shrinking to `lent.clamp(1, processors)`.
    const KEEP_UP_TO_CAP: bool;
}

impl RegionRetention for Vec<u64> {
    const KEEP_UP_TO_CAP: bool = false;
}

impl RegionRetention for crate::encoding::DecompressionWorkspace {
    const KEEP_UP_TO_CAP: bool = true;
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
        let mut regions = self.regions();
        regions.lent = regions.lent.saturating_sub(1);
        regions.idle.extend(region);
        let processors =
            *PROCESSORS.get_or_init(|| std::thread::available_parallelism().map_or(1, usize::from));
        let bound = if R::KEEP_UP_TO_CAP {
            // a read decoder pool: keep up to min(processors, READ_POOL_CAP)
            // idle decoders, so idle memory stays at most READ_POOL_CAP
            // workspaces (8 MiB at the default) and never grows with a large
            // CPU count
            processors.min(READ_POOL_CAP)
        } else {
            // a Save pool: keep what is in use, at most the CPU count
            regions.lent.clamp(1, processors)
        };
        let keep = bound.min(regions.idle.len());
        let surplus = regions.idle.split_off(keep);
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
