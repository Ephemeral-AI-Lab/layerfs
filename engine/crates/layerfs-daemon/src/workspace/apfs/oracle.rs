//! Lazy Block-Access Oracle for zero-materialization `LazyHttpServer` APFSX
//! mounts: tracks every metadata block index served over HTTP so `scan_diff`
//! and `scan_live` skip untouched subtrees with zero syscalls or HTTP faults.
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
};

const MAX_DIR_INTERVALS: usize = 64;

/// Lock-free atomic bitset of served `LazyImageBacking::meta_blocks` indices.
pub struct LazyBlockTracker {
    num_blocks: usize,
    words: Box<[AtomicU64]>,
}

fn any_bit_set(num_blocks: usize, lo: u32, hi: u32, mut word_at: impl FnMut(usize) -> u64) -> bool {
    let lo = lo as usize;
    let hi = (hi as usize).min(num_blocks.saturating_sub(1));
    if lo > hi || num_blocks == 0 {
        return false;
    }
    let (first_w, last_w) = (lo >> 6, hi >> 6);
    for w in first_w..=last_w {
        let start_bit = if w == first_w { lo & 63 } else { 0 };
        let end_bit = if w == last_w { hi & 63 } else { 63 };
        let width = end_bit - start_bit + 1;
        let mask = if width == 64 {
            u64::MAX
        } else {
            ((1u64 << width) - 1) << start_bit
        };
        if (word_at(w) & mask) != 0 {
            return true;
        }
    }
    false
}

impl LazyBlockTracker {
    pub fn new(num_blocks: usize) -> Self {
        let words = (0..num_blocks.div_ceil(64))
            .map(|_| AtomicU64::new(0))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self { num_blocks, words }
    }

    #[inline]
    pub fn mark_idx(&self, idx: usize) {
        if idx < self.num_blocks {
            self.words[idx >> 6].fetch_or(1u64 << (idx & 63), Ordering::Release);
        }
    }

    #[inline]
    pub fn mark_range(&self, start_idx: usize, end_idx_excl: usize) {
        for idx in start_idx..end_idx_excl.min(self.num_blocks) {
            self.mark_idx(idx);
        }
    }

    pub fn snapshot(&self) -> Box<[u64]> {
        self.words
            .iter()
            .map(|w| w.load(Ordering::Acquire))
            .collect::<Vec<_>>()
            .into_boxed_slice()
    }

    #[inline]
    pub fn any_read_in_words(words: &[u64], num_blocks: usize, lo: u32, hi: u32) -> bool {
        any_bit_set(num_blocks, lo, hi, |w| words.get(w).copied().unwrap_or(0))
    }

    #[inline]
    pub fn any_read_in(&self, lo: u32, hi: u32) -> bool {
        any_bit_set(self.num_blocks, lo, hi, |w| {
            self.words[w].load(Ordering::Acquire)
        })
    }
}

/// Per-directory metadata coverage built during `synthesize_root`.
pub struct DirOracleEntry {
    pub subtree_manifest_count: usize,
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
    pub fn disable(&self) {
        self.disabled.store(true, Ordering::Release);
    }

    pub fn enabled(&self) -> bool {
        !self.disabled.load(Ordering::Acquire)
    }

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

    pub fn untouched_descendant_count(&self, rel: &[u8]) -> Option<usize> {
        if self.disabled.load(Ordering::Acquire) {
            return None;
        }
        let entry = self.spec.dirs.get(rel)?;
        entry
            .meta_idx_ranges
            .iter()
            .all(|&(lo, hi)| !self.tracker.any_read_in(lo, hi))
            .then_some(entry.subtree_manifest_count)
    }
}

/// Point-in-time snapshot of [`LazyScanOracle`] captured before a scan begins.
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
        entry
            .meta_idx_ranges
            .iter()
            .all(|&(lo, hi)| !LazyBlockTracker::any_read_in_words(&self.words, n, lo, hi))
            .then_some(entry.subtree_manifest_count)
    }
}

/// Merges overlapping or adjacent inclusive intervals in-place; returns `false`
/// if more than `MAX_DIR_INTERVALS` remain.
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
