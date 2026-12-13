//! Information-theoretic Lazy Block-Access Oracle for zero-materialization
//! `LazyHttpServer` APFSX mounts.
//!
//! On a lazy mount, the `.shadow` file starts completely empty and
//! `LazyHttpServer` is the sole source of bytes for the virtual disk. Before
//! `apfs.kext` can inspect, open, chmod, utime, pwrite, mmap, unlink, create,
//! or rename anything inside directory `D` (or via an open descriptor or
//! hardlink targeting an inode under `D`), `apfs.kext` must first fetch at
//! least one `FSROOT` leaf block belonging to `D` or one of its descendants
//! over HTTP.
//!
//! `LazyBlockTracker` records every metadata block index ever returned by
//! `LazyHttpServer` in a lock-free `AtomicU64` bitset (`~1 ns/req`). At
//! `scan_diff` / `scan_live` time, `LazyScanOracle` checks whether every
//! `FSROOT` leaf block covering directory `D`'s subtree (`D`'s `INODE`/`DREC`s
//! plus every descendant `INODE`/`DREC`/`XATTR`/`FILE_EXTENT`, including
//! hardlinked inodes reachable under `D`) remains unread. If so, `D`'s entire
//! subtree is provably identical to `Manifest` and is skipped with zero
//! syscalls and zero HTTP block faults.
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
};

/// Maximum merged physical-block intervals kept per directory before marking
/// that directory always-scan (conservative fallback for pathological layouts).
const MAX_DIR_INTERVALS: usize = 64;

/// Lock-free atomic bitset tracking which `LazyImageBacking::meta_blocks`
/// indices have ever been served to `DiskImages2` over HTTP.
pub struct LazyBlockTracker {
    num_blocks: usize,
    words: Box<[AtomicU64]>,
}

impl LazyBlockTracker {
    pub fn new(num_blocks: usize) -> Self {
        let word_count = num_blocks.div_ceil(64);
        let mut words = Vec::with_capacity(word_count);
        for _ in 0..word_count {
            words.push(AtomicU64::new(0));
        }
        Self {
            num_blocks,
            words: words.into_boxed_slice(),
        }
    }

    #[inline]
    pub fn mark_idx(&self, idx: usize) {
        if idx < self.num_blocks {
            let w = idx >> 6;
            let bit = 1u64 << (idx & 63);
            self.words[w].fetch_or(bit, Ordering::Release);
        }
    }

    #[inline]
    pub fn mark_range(&self, start_idx: usize, end_idx_excl: usize) {
        let end = end_idx_excl.min(self.num_blocks);
        for idx in start_idx..end {
            self.mark_idx(idx);
        }
    }

    /// Takes an immutable point-in-time snapshot of the bitset so a scan's own
    /// parent-directory `getattrlistbulk` reads never self-invalidate sibling
    /// directories that were provably untouched before the scan began.
    pub fn snapshot(&self) -> Box<[u64]> {
        self.words
            .iter()
            .map(|w| w.load(Ordering::Acquire))
            .collect::<Vec<_>>()
            .into_boxed_slice()
    }

    /// Returns true if any metadata block index in `[lo..=hi]` is set in `words`.
    #[inline]
    pub fn any_read_in_words(words: &[u64], num_blocks: usize, lo: u32, hi: u32) -> bool {
        let lo = lo as usize;
        let hi = (hi as usize).min(num_blocks.saturating_sub(1));
        if lo > hi || num_blocks == 0 {
            return false;
        }
        let first_w = lo >> 6;
        let last_w = hi >> 6;
        for (w, &word) in words
            .iter()
            .enumerate()
            .skip(first_w)
            .take(last_w - first_w + 1)
        {
            let start_bit = if w == first_w { lo & 63 } else { 0 };
            let end_bit = if w == last_w { hi & 63 } else { 63 };
            let width = end_bit - start_bit + 1;
            let mask = if width == 64 {
                u64::MAX
            } else {
                ((1u64 << width) - 1) << start_bit
            };
            if (word & mask) != 0 {
                return true;
            }
        }
        false
    }

    /// Returns true if any metadata block index in `[lo..=hi]` has been served.
    #[inline]
    pub fn any_read_in(&self, lo: u32, hi: u32) -> bool {
        let lo = lo as usize;
        let hi = (hi as usize).min(self.num_blocks.saturating_sub(1));
        if lo > hi || self.num_blocks == 0 {
            return false;
        }
        let first_w = lo >> 6;
        let last_w = hi >> 6;
        for w in first_w..=last_w {
            let start_bit = if w == first_w { lo & 63 } else { 0 };
            let end_bit = if w == last_w { hi & 63 } else { 63 };
            let width = end_bit - start_bit + 1;
            let mask = if width == 64 {
                u64::MAX
            } else {
                ((1u64 << width) - 1) << start_bit
            };
            if (self.words[w].load(Ordering::Acquire) & mask) != 0 {
                return true;
            }
        }
        false
    }
}

/// Per-directory metadata coverage built during `synthesize_root`.
pub struct DirOracleEntry {
    /// Exact number of `Manifest::entries` strictly beneath this directory
    /// (excluding the directory entry itself).
    pub subtree_manifest_count: usize,
    /// Merged inclusive index ranges `[lo..=hi]` into `meta_blocks` covering
    /// every `FSROOT` leaf block touching this directory or any descendant.
    pub meta_idx_ranges: Vec<(u32, u32)>,
}

/// Pre-bound oracle data produced alongside `LazyImageBacking`.
pub struct LazyDirOracleSpec {
    dirs: HashMap<Vec<u8>, DirOracleEntry>,
}

impl LazyDirOracleSpec {
    pub fn new(dirs: HashMap<Vec<u8>, DirOracleEntry>) -> Self {
        Self { dirs }
    }

    pub fn bind(self, tracker: Arc<LazyBlockTracker>) -> LazyScanOracle {
        Arc::new(self).bind_arc(tracker)
    }

    pub fn bind_arc(self: Arc<Self>, tracker: Arc<LazyBlockTracker>) -> LazyScanOracle {
        LazyScanOracle {
            tracker,
            spec: self,
            disabled: AtomicBool::new(false),
        }
    }
}

/// Live scan-pruning oracle bound to a running `LazyHttpServer`'s tracker.
pub struct LazyScanOracle {
    tracker: Arc<LazyBlockTracker>,
    spec: Arc<LazyDirOracleSpec>,
    disabled: AtomicBool,
}

impl LazyScanOracle {
    /// Permanently disables pruning (used after `apply_installed` resets the
    /// live tree to a new committed root).
    pub fn disable(&self) {
        self.disabled.store(true, Ordering::Release);
    }

    /// False once [`Self::disable`] ran.
    pub fn enabled(&self) -> bool {
        !self.disabled.load(Ordering::Acquire)
    }

    /// Captures a point-in-time snapshot of served blocks before a scan starts.
    pub fn snapshot(&self) -> LazyOracleSnapshot<'_> {
        let disabled = self.disabled.load(Ordering::Acquire);
        let words = if disabled {
            Box::new([])
        } else {
            self.tracker.snapshot()
        };
        LazyOracleSnapshot {
            oracle: self,
            words,
            disabled,
        }
    }

    /// Returns `Some(subtree_manifest_count)` if and only if directory `rel`
    /// is proven untouched (`apfs.kext` has never read any `FSROOT` leaf block
    /// of `rel` or any descendant/hardlink reachable beneath `rel`).
    pub fn untouched_descendant_count(&self, rel: &[u8]) -> Option<usize> {
        if self.disabled.load(Ordering::Acquire) {
            return None;
        }
        let entry = self.spec.dirs.get(rel)?;
        for &(lo, hi) in &entry.meta_idx_ranges {
            if self.tracker.any_read_in(lo, hi) {
                return None;
            }
        }
        Some(entry.subtree_manifest_count)
    }
}

/// Point-in-time snapshot of [`LazyScanOracle`] captured before a directory
/// scan begins so the scan's own `getattrlistbulk(root_fd)` reads of sibling
/// directory inodes do not self-invalidate untouched subtrees during that scan.
pub struct LazyOracleSnapshot<'a> {
    oracle: &'a LazyScanOracle,
    words: Box<[u64]>,
    disabled: bool,
}

impl LazyOracleSnapshot<'_> {
    pub fn untouched_descendant_count(&self, rel: &[u8]) -> Option<usize> {
        if self.disabled {
            return None;
        }
        let entry = self.oracle.spec.dirs.get(rel)?;
        let n = self.oracle.tracker.num_blocks;
        for &(lo, hi) in &entry.meta_idx_ranges {
            if LazyBlockTracker::any_read_in_words(&self.words, n, lo, hi) {
                return None;
            }
        }
        Some(entry.subtree_manifest_count)
    }
}

/// Merges overlapping or adjacent inclusive intervals in-place. Returns `false`
/// (signaling caller to mark the directory unprunable) if the merged interval
/// count exceeds `MAX_DIR_INTERVALS`.
pub fn compact_intervals(ranges: &mut Vec<(u32, u32)>) -> bool {
    if ranges.is_empty() {
        return true;
    }
    ranges.sort_unstable_by_key(|&(lo, hi)| (lo, hi));
    let mut write = 0usize;
    for i in 1..ranges.len() {
        let (lo, hi) = ranges[i];
        if lo <= ranges[write].1.saturating_add(1) {
            ranges[write].1 = ranges[write].1.max(hi);
        } else {
            write += 1;
            ranges[write] = (lo, hi);
        }
    }
    ranges.truncate(write + 1);
    ranges.len() <= MAX_DIR_INTERVALS
}
