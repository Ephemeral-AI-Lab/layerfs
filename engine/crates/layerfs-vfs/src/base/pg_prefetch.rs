//! Bounded directory-cohort medium-file batching and sequential large-file
//! background sibling prefetch for remote PostgreSQL Stores (#384).
//!
//! Strictly gated to providers where `SiblingReads::prefers_sibling_batches()`
//! returns `true` (PostgreSQL). Medium-file batching runs on the foreground
//! demand with zero extra threads or connections and charges directory-cohort
//! metadata to `state.cache`'s sibling allowance. Large-file sibling prefetch
//! reuses the Store's existing `#413` `Fetchers` pool (capped at 2 live
//! sibling workers, adding up to +2 threads and +2 pooled PG connections
//! during active large-file runs inside `POOL_CAP`) and places prefetched
//! chunks in a dedicated probation bucket so unused prefetches never evict
//! the hot working set or couple into small/medium circuit breakers.
use crate::base::streams::{Binding, SIBLING_PREFETCH_BYTES};
use layerfs_content::{policy::WHOLE_FILE_CANONICAL_OVERHEAD, ObjectId};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    ops::{Bound, Range},
    sync::Arc,
};

/// Medium whole-file upper bound matching PostgreSQL `small_file_threshold_bytes`.
pub(crate) const PG_MEDIUM_SIBLING_MAX_BYTES: u64 = 128 * 1024;
/// Large chunked sibling window prefetched onto existing `#413` `Fetchers`.
pub(crate) const PG_LARGE_MIN_BYTES: u64 = 512 * 1024;
pub(crate) const PG_LARGE_MAX_BYTES: u64 = 4 * 1024 * 1024;
const PG_MEDIUM_WAVE_FILES: usize = 16;
const PG_LARGE_WAVE_BYTES: u64 = 4 * 1024 * 1024;
const PG_LARGE_LOOKAHEAD: usize = 2;
const PG_LARGE_SCAN_SPAN: u64 = 8;
const PG_MAX_DIRS: usize = 64;
const PG_MAX_ENTRIES_PER_DIR: usize = 128;
const PG_MAX_LARGE_RUNS: usize = 8;
const PG_LARGE_GAP: u64 = 16;
const PG_LARGE_MIN_DISTINCT: usize = 3;
const PG_LARGE_ENQUEUED_CAP: usize = 64;
const PG_DIR_CHARGE: usize = 256;
const PG_ENTRY_CHARGE: usize = 160;
const PG_CIRCUIT_BREAKER_EVICTIONS: u64 = 32;
const PG_CIRCUIT_BREAKER_COOLDOWN_READS: u32 = 64;

#[derive(Clone, Copy)]
struct Entry {
    root: ObjectId,
    length: u64,
}

struct DirCohort {
    entries: BTreeMap<Arc<[u8]>, Entry>,
    serials: Vec<u64>,
    opened_distinct: BTreeSet<Arc<[u8]>>,
    last_use: u64,
    bytes: usize,
    prefetched_files: u64,
    evictions_baseline: u64,
    cooldown: u32,
}

struct LargeRun {
    last: Binding,
    read: usize,
    scanned_until: u64,
    queued: VecDeque<(u64, ObjectId, u64)>,
    enqueued: VecDeque<ObjectId>,
    prefetched_files: u64,
    evictions_baseline: u64,
    cooldown: u32,
}

impl LargeRun {
    fn new(last: Binding, large_unused_evictions: u64) -> Self {
        Self {
            last,
            read: 1,
            scanned_until: 0,
            queued: VecDeque::new(),
            enqueued: VecDeque::new(),
            prefetched_files: 0,
            evictions_baseline: large_unused_evictions,
            cooldown: 0,
        }
    }

    fn matches(&self, file: Binding) -> bool {
        self.last.0 == file.0
            && file.1 > self.last.1
            && file.1 <= self.last.1.saturating_add(PG_LARGE_GAP)
    }

    fn remember_enqueued(&mut self, root: ObjectId) -> bool {
        if self.enqueued.contains(&root) {
            return false;
        }
        if self.enqueued.len() >= PG_LARGE_ENQUEUED_CAP {
            self.enqueued.pop_front();
        }
        self.enqueued.push_back(root);
        true
    }
}

/// Bounded remote-PG sibling prefetch state kept inside [`super::streams::Streams`].
#[derive(Default)]
pub(crate) struct PgPrefetch {
    dirs: BTreeMap<Binding, DirCohort>,
    bindings: BTreeMap<Binding, (u64, Arc<[u8]>)>,
    epoch: u64,
    bytes: usize,
    large_runs: VecDeque<LargeRun>,
}

impl PgPrefetch {
    /// Bytes currently charged for directory cohorts, entries, names, and bindings.
    pub(crate) fn charged_bytes(&self) -> usize {
        self.bytes
    }

    fn evict_oldest_dir(&mut self, except: Option<Binding>) -> bool {
        let Some(oldest) = self
            .dirs
            .iter()
            .filter(|(k, _)| Some(**k) != except)
            .min_by_key(|(_, cohort)| cohort.last_use)
            .map(|(k, _)| *k)
        else {
            return false;
        };
        if let Some(removed) = self.dirs.remove(&oldest) {
            self.bytes = self.bytes.saturating_sub(removed.bytes);
            for serial in removed.serials {
                self.bindings.remove(&(oldest.0, serial));
            }
            return true;
        }
        false
    }

    /// Remembers directory regular files up to [`PG_MEDIUM_SIBLING_MAX_BYTES`]
    /// within [`PG_MAX_DIRS`] x [`PG_MAX_ENTRIES_PER_DIR`] and `budget` bytes.
    /// Returns the total bytes currently held by directory cohorts.
    pub(crate) fn remember_dir(
        &mut self,
        dir: Binding,
        window: &[(Arc<[u8]>, u64, ObjectId, u64)],
        budget: usize,
        unused_evictions: u64,
    ) -> usize {
        self.epoch = self.epoch.saturating_add(1);
        let epoch = self.epoch;
        if let Some(cohort) = self.dirs.get_mut(&dir) {
            cohort.last_use = epoch;
        }
        for (name, serial, root, length) in window {
            if *length == 0
                || *length > PG_MEDIUM_SIBLING_MAX_BYTES
                || self.bindings.contains_key(&(dir.0, *serial))
            {
                continue;
            }
            if let Some(cohort) = self.dirs.get(&dir) {
                if cohort.entries.len() >= PG_MAX_ENTRIES_PER_DIR
                    || cohort.entries.contains_key(name)
                {
                    continue;
                }
            }
            let entry_charge = PG_ENTRY_CHARGE + name.len();
            let dir_overhead = if self.dirs.contains_key(&dir) {
                0
            } else {
                PG_DIR_CHARGE
            };
            if entry_charge + dir_overhead > budget {
                continue;
            }
            while !self.dirs.contains_key(&dir) && self.dirs.len() >= PG_MAX_DIRS {
                if !self.evict_oldest_dir(Some(dir)) {
                    break;
                }
            }
            while self.bytes.saturating_add(entry_charge + dir_overhead) > budget {
                if !self.evict_oldest_dir(Some(dir)) {
                    break;
                }
            }
            if self.bytes.saturating_add(entry_charge + dir_overhead) > budget {
                continue;
            }
            let inserted_new_dir = !self.dirs.contains_key(&dir);
            if inserted_new_dir && self.dirs.len() >= PG_MAX_DIRS {
                continue;
            }
            let cohort = self.dirs.entry(dir).or_insert_with(|| DirCohort {
                entries: BTreeMap::new(),
                serials: Vec::new(),
                opened_distinct: BTreeSet::new(),
                last_use: epoch,
                bytes: PG_DIR_CHARGE,
                prefetched_files: 0,
                evictions_baseline: unused_evictions,
                cooldown: 0,
            });
            cohort.last_use = epoch;
            cohort.entries.insert(
                name.clone(),
                Entry {
                    root: *root,
                    length: *length,
                },
            );
            cohort.serials.push(*serial);
            cohort.bytes += entry_charge;
            self.bytes += entry_charge + dir_overhead;
            self.bindings
                .insert((dir.0, *serial), (dir.1, name.clone()));
        }
        self.bytes
    }

    /// Resets a medium cohort's eviction baseline when a cached medium file is
    /// served, confirming prior prefetch hits.
    pub(crate) fn note_medium_hit(&mut self, binding: Binding, unused_evictions: u64) {
        let Some((parent, name)) = self.bindings.get(&binding).cloned() else {
            return;
        };
        if let Some(cohort) = self.dirs.get_mut(&(binding.0, parent)) {
            if cohort.opened_distinct.len() < 16 {
                cohort.opened_distinct.insert(name);
            }
            cohort.evictions_baseline = unused_evictions;
            cohort.cooldown = 0;
        }
    }

    /// Plans a foreground `read_siblings_verified` batch for medium/small files
    /// (`<= 128 KiB`) after at least 2 distinct medium files are read in the directory.
    pub(crate) fn plan_medium_batch(
        &mut self,
        binding: Binding,
        demanded: ObjectId,
        max_bytes: u64,
        unused_evictions: u64,
        mut is_cached: impl FnMut(ObjectId) -> bool,
    ) -> Vec<ObjectId> {
        let Some((parent, name)) = self.bindings.get(&binding).cloned() else {
            return Vec::new();
        };
        let dir = (binding.0, parent);
        let Some(cohort) = self.dirs.get_mut(&dir) else {
            return Vec::new();
        };
        let current_len = cohort.entries.get(&name).map_or(0, |e| e.length);
        if current_len == 0 || current_len > PG_MEDIUM_SIBLING_MAX_BYTES {
            return Vec::new();
        }
        self.epoch = self.epoch.saturating_add(1);
        cohort.last_use = self.epoch;
        if cohort.opened_distinct.len() < 16 {
            cohort.opened_distinct.insert(name.clone());
        }
        if cohort.opened_distinct.len() < 2 {
            return Vec::new();
        }
        if cohort.cooldown > 0 {
            cohort.cooldown -= 1;
            if cohort.cooldown == 0 {
                cohort.evictions_baseline = unused_evictions;
            }
            return Vec::new();
        }
        if cohort.prefetched_files >= 8
            && unused_evictions.saturating_sub(cohort.evictions_baseline)
                >= PG_CIRCUIT_BREAKER_EVICTIONS
        {
            cohort.cooldown = PG_CIRCUIT_BREAKER_COOLDOWN_READS;
            return Vec::new();
        }
        let budget = SIBLING_PREFETCH_BYTES.min(max_bytes);
        let mut ids = vec![demanded];
        let mut seen = BTreeSet::from([demanded]);
        let mut bytes = current_len.saturating_add(WHOLE_FILE_CANONICAL_OVERHEAD as u64);
        let after = cohort
            .entries
            .range::<[u8], _>((Bound::Excluded(name.as_ref()), Bound::Unbounded));
        let before = cohort
            .entries
            .range::<[u8], _>((Bound::Unbounded, Bound::Excluded(name.as_ref())))
            .rev();
        for (_, entry) in after.chain(before) {
            if entry.length == 0
                || entry.length > PG_MEDIUM_SIBLING_MAX_BYTES
                || is_cached(entry.root)
                || !seen.insert(entry.root)
            {
                continue;
            }
            let width = entry
                .length
                .saturating_add(WHOLE_FILE_CANONICAL_OVERHEAD as u64);
            if bytes.saturating_add(width) > budget {
                break;
            }
            bytes += width;
            ids.push(entry.root);
            if ids.len() >= PG_MEDIUM_WAVE_FILES {
                break;
            }
        }
        if ids.len() >= 2 {
            cohort.prefetched_files = cohort
                .prefetched_files
                .saturating_add((ids.len() - 1) as u64);
            ids
        } else {
            Vec::new()
        }
    }

    /// Advances the large-file run for `(file, root, length)`. When at least
    /// [`PG_LARGE_MIN_DISTINCT`] consecutive large files (`512 KiB..=4 MiB`)
    /// have been read, `can_scan` is `true` (worker room exists), and the queue
    /// needs refilling, returns the inode serial range to scan once in a batched
    /// `numbered()` call. Uses `large_unused_evictions` from the dedicated
    /// large-sibling probation bucket, decoupled from small/medium evictions.
    pub(crate) fn advance_large_run(
        &mut self,
        file: Binding,
        root: ObjectId,
        length: u64,
        large_unused_evictions: u64,
        can_scan: bool,
    ) -> Option<Range<u64>> {
        if !(PG_LARGE_MIN_BYTES..=PG_LARGE_MAX_BYTES).contains(&length) {
            return None;
        }
        if self.large_runs.iter().any(|run| run.last == file) {
            return None;
        }
        let pos = self.large_runs.iter().rposition(|run| run.matches(file));
        let mut run = pos
            .and_then(|i| self.large_runs.remove(i))
            .unwrap_or_else(|| LargeRun::new(file, large_unused_evictions));
        if pos.is_some() {
            run.last = file;
            run.read = run.read.saturating_add(1);
            if run.enqueued.contains(&root) {
                run.evictions_baseline = large_unused_evictions;
                run.cooldown = 0;
            }
        }
        while run.queued.front().is_some_and(|(s, _, _)| *s <= file.1) {
            run.queued.pop_front();
        }
        if run.cooldown > 0 {
            run.cooldown -= 1;
            if run.cooldown == 0 {
                run.evictions_baseline = large_unused_evictions;
            }
        } else if run.prefetched_files >= 8
            && large_unused_evictions.saturating_sub(run.evictions_baseline)
                >= PG_CIRCUIT_BREAKER_EVICTIONS
        {
            run.cooldown = PG_CIRCUIT_BREAKER_COOLDOWN_READS;
        }
        let need_scan = can_scan
            && run.cooldown == 0
            && run.read >= PG_LARGE_MIN_DISTINCT
            && run.queued.len() < PG_LARGE_LOOKAHEAD;
        let scan = need_scan.then(|| {
            let start = run.scanned_until.max(file.1.saturating_add(1));
            let end = start.saturating_add(PG_LARGE_SCAN_SPAN);
            run.scanned_until = end;
            start..end
        });
        self.large_runs.push_back(run);
        if self.large_runs.len() > PG_MAX_LARGE_RUNS {
            self.large_runs.pop_front();
        }
        scan
    }

    /// Feeds scanned candidate `(serial, root, length)` rows into `file`'s run
    /// (even when `limit == 0`, so scanned rows are never lost) and selects up
    /// to [`PG_LARGE_LOOKAHEAD`] uncached large siblings within
    /// [`PG_LARGE_WAVE_BYTES`]. Call [`Self::note_large_dispatched`] with the
    /// count actually started on the fetcher pool.
    pub(crate) fn select_large_siblings(
        &mut self,
        file: Binding,
        candidates: Vec<(u64, ObjectId, u64)>,
        limit: usize,
        mut is_cached: impl FnMut(ObjectId) -> bool,
    ) -> Vec<(ObjectId, u64)> {
        let Some(run) = self
            .large_runs
            .iter_mut()
            .rev()
            .find(|run| run.last == file)
        else {
            return Vec::new();
        };
        for (serial, root, len) in candidates {
            if run.queued.len() >= PG_LARGE_ENQUEUED_CAP {
                break;
            }
            if serial > file.1
                && (PG_LARGE_MIN_BYTES..=PG_LARGE_MAX_BYTES).contains(&len)
                && !run.queued.iter().any(|(s, _, _)| *s == serial)
            {
                run.queued.push_back((serial, root, len));
            }
        }
        if run.cooldown > 0 || run.read < PG_LARGE_MIN_DISTINCT || limit == 0 {
            return Vec::new();
        }
        let mut plan = Vec::new();
        let mut bytes = 0_u64;
        while let Some((serial, root, len)) = run.queued.pop_front() {
            if serial <= file.1 || is_cached(root) || !run.remember_enqueued(root) {
                continue;
            }
            if bytes.saturating_add(len) > PG_LARGE_WAVE_BYTES && !plan.is_empty() {
                run.queued.push_front((serial, root, len));
                break;
            }
            bytes += len;
            plan.push((root, len));
            if plan.len() >= PG_LARGE_LOOKAHEAD.min(limit) {
                break;
            }
        }
        plan
    }

    /// Counts background sibling prefetches that were actually dispatched.
    pub(crate) fn note_large_dispatched(&mut self, file: Binding, count: usize) {
        if count == 0 {
            return;
        }
        if let Some(run) = self
            .large_runs
            .iter_mut()
            .rev()
            .find(|run| run.last == file)
        {
            run.prefetched_files = run.prefetched_files.saturating_add(count as u64);
        }
    }
}
