//! Sequential read-ahead streams (#97/#272) and directory-keyed small-file
//! sibling prefetch groups (#288 A2), kept alongside the shared cache allowance.
use layerfs_content::{policy::WHOLE_FILE_CANONICAL_OVERHEAD, ObjectId};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

/// Small-file sibling prefetch bounds (#288 A2, disjoint from chunked read-ahead).
pub(crate) const SIBLING_SMALL_FILE_MAX_BYTES: u64 = 8 * 1024;
/// Remote PG sibling prefetch bounds (#384):
/// - Medium whole-files (<= 128 KiB) piggyback on foreground `read_siblings`
///   to collapse serial RTTs at 15-30 ms WAN latency with zero extra connections.
/// - Large chunked siblings (>= 512 KiB, up to 4 MiB) pipeline asynchronously
///   on the 2-worker `StorePrefetcher` to overlap PG I/O with decode CPU.
pub(crate) const PG_MEDIUM_SIBLING_MAX_BYTES: u64 = 128 * 1024;
pub(crate) const ASYNC_LARGE_FILE_MIN_BYTES: u64 = 512 * 1024;
pub(crate) const ASYNC_SIBLING_MAX_BYTES: u64 = 4 * 1024 * 1024;
const ASYNC_MAX_DIRS: usize = 64;
const PG_MEDIUM_WAVE_BYTES: u64 = 1024 * 1024;
const PG_MEDIUM_WAVE_FILES: usize = 16;
const ASYNC_LARGE_WAVE_BYTES: u64 = 4 * 1024 * 1024;
const ASYNC_CIRCUIT_BREAKER_EVICTIONS: u64 = 32;
const SIBLING_ENTRY_CHARGE: usize = 192;
const SIBLING_GROUP_CHARGE: usize = 256;
pub(crate) const SIBLING_BUDGET_DIVISOR: usize = 16;
pub(crate) const SIBLING_RAMP_START: usize = 8;
const SIBLING_RAMP_MID: usize = 32;
const SIBLING_RAMP_MAX: usize = 128;
pub(crate) const SIBLING_PREFETCH_BYTES: u64 = 1024 * 1024;
pub(crate) const SIBLING_PREFETCH_MIN_CACHE: usize = 4 * 1024 * 1024;

/// One followed stream: a read of content `root` that starts at `next`
/// continues it. `until` is how far it has fetched: the planned end of its
/// last read-ahead, lowered to where that read-ahead stopped once it
/// succeeded.
#[derive(Clone, Copy)]
struct Ahead {
    root: ObjectId,
    next: u64,
    until: u64,
}

/// A directory or inode serial in a particular immutable filesystem view.
pub(crate) type Binding = (ObjectId, u64);

pub(crate) struct Sibling<'a> {
    pub name: &'a [u8],
    pub serial: u64,
    pub root: ObjectId,
}

#[derive(Clone, Copy)]
struct SmallFile {
    serial: u64,
    root: ObjectId,
    length: u64,
}

struct SiblingGroup {
    entries: BTreeMap<Arc<[u8]>, SmallFile>,
    last: Option<Arc<[u8]>>,
    ramp: usize,
    last_use: u64,
    bytes: usize,
}
impl SiblingGroup {
    fn new(epoch: u64) -> Self {
        Self {
            entries: BTreeMap::new(),
            last: None,
            ramp: SIBLING_RAMP_START,
            last_use: epoch,
            bytes: SIBLING_GROUP_CHARGE,
        }
    }

    fn sequential(&self, name: &Arc<[u8]>) -> bool {
        self.last.as_ref().is_some_and(|last| {
            self.entries
                .range::<[u8], _>((
                    std::ops::Bound::Excluded(last.as_ref()),
                    std::ops::Bound::Unbounded,
                ))
                .next()
                .is_some_and(|(next, _)| next == name)
        })
    }
}

/// Planned asynchronous sibling prefetch work for a remote PostgreSQL Store (#384).
#[derive(Default)]
pub(crate) struct AsyncPrefetchPlan {
    /// Whole-file or medium-file content roots to fetch in one batched PG wave.
    pub objects: Vec<ObjectId>,
    /// Large chunked sibling `(content_root, logical_len)` pairs to pipeline.
    pub files: Vec<(ObjectId, u64)>,
}

struct AsyncDirCohort {
    entries: BTreeMap<Arc<[u8]>, SmallFile>,
    opened_distinct: BTreeSet<Arc<[u8]>>,
    enqueued_roots: BTreeSet<ObjectId>,
    last_use: u64,
    prefetched_files: u64,
    evictions_baseline: u64,
    paused: bool,
}

/// The sequential streams one cache allowance follows, least recently read
/// first. They live with the cache, not with a client: the daemon gives each
/// kernel request its own operation client, so a stream must outlive the
/// client that read it (layerfs-project #97).
#[derive(Default)]
pub(crate) struct Streams {
    ahead: Vec<Ahead>,
    sibling_groups: BTreeMap<Binding, SiblingGroup>,
    sibling_lru: BTreeMap<(u64, Binding), ()>,
    /// A singly linked inode's parent and name, within its own base.
    sibling_bindings: BTreeMap<Binding, (u64, Arc<[u8]>)>,
    last_dir: Option<Binding>,
    sibling_bytes: usize,
    sibling_epoch: u64,
    /// Bounded directory cohort tracker for remote PG async prefetch (#384).
    async_dirs: BTreeMap<Binding, AsyncDirCohort>,
    async_bindings: BTreeMap<Binding, (u64, Arc<[u8]>)>,
    async_epoch: u64,
}
impl Streams {
    /// Records a read of `start..end` of `root` and returns how far its
    /// stream had fetched when it continues one.
    pub(crate) fn follow(
        &mut self,
        root: ObjectId,
        start: u64,
        end: u64,
        most: usize,
    ) -> Option<u64> {
        let found = self
            .ahead
            .iter()
            .position(|last| last.root == root && last.next == start);
        let until = found.map(|index| self.ahead.remove(index).until);
        self.ahead.push(Ahead {
            root,
            next: end,
            until: until.unwrap_or(end).max(end),
        });
        let excess = self.ahead.len().saturating_sub(most.max(1));
        self.ahead.drain(..excess);
        until
    }
    /// The latest read's stream has fetched up to `until`.
    pub(crate) fn fetched(&mut self, until: u64) {
        if let Some(last) = self.ahead.last_mut() {
            last.until = last.until.max(until);
        }
    }
    /// The stream that a read of `root` ending at `read` continued, with a
    /// read-ahead planned up to `planned`, fetched only up to `stop`.
    pub(crate) fn stopped(&mut self, root: ObjectId, planned: u64, read: u64, stop: u64) {
        if let Some(ahead) = self
            .ahead
            .iter_mut()
            .find(|ahead| ahead.root == root && ahead.until == planned && ahead.next >= read)
        {
            ahead.until = ahead.until.min(stop);
        }
    }
    fn touch_dir(&mut self, dir: Binding) {
        self.sibling_epoch = self.sibling_epoch.saturating_add(1);
        let epoch = self.sibling_epoch;
        if let Some(group) = self.sibling_groups.get_mut(&dir) {
            self.sibling_lru.remove(&(group.last_use, dir));
            group.last_use = epoch;
            self.sibling_lru.insert((epoch, dir), ());
        }
    }

    fn evict_dir(&mut self, dir: Binding) {
        if let Some(group) = self.sibling_groups.remove(&dir) {
            self.sibling_lru.remove(&(group.last_use, dir));
            self.sibling_bytes -= group.bytes;
            for entry in group.entries.values() {
                self.sibling_bindings.remove(&(dir.0, entry.serial));
            }
            if self.last_dir == Some(dir) {
                self.last_dir = None;
            }
        }
    }

    /// Merges a listing window by name and charges the bindings and group
    /// indexes to the sibling allowance, including the actual name bytes.
    pub(crate) fn remember_directory_siblings(
        &mut self,
        dir: Binding,
        window: impl IntoIterator<Item = (Arc<[u8]>, u64, ObjectId, u64)>,
        budget: usize,
    ) -> usize {
        self.touch_dir(dir);
        for (name, serial, root, length) in window {
            if length == 0
                || length > SIBLING_SMALL_FILE_MAX_BYTES
                || self.sibling_bindings.contains_key(&(dir.0, serial))
            {
                continue;
            }
            let charge = SIBLING_ENTRY_CHARGE + name.len();
            if charge + SIBLING_GROUP_CHARGE > budget {
                continue;
            }
            // Do not evict the active group's observed prefix to remember
            // more of the same directory. Unremembered positions read normally.
            while self.sibling_bytes + charge + self.group_charge(dir) > budget {
                let Some((_, oldest)) = self.sibling_lru.keys().next().copied() else {
                    break;
                };
                if oldest == dir {
                    break;
                }
                self.evict_dir(oldest);
            }
            let overhead = self.group_charge(dir);
            if self.sibling_bytes + charge + overhead > budget {
                continue;
            }
            let group = self.sibling_groups.entry(dir).or_insert_with(|| {
                let epoch = self.sibling_epoch;
                self.sibling_lru.insert((epoch, dir), ());
                SiblingGroup::new(epoch)
            });
            group.entries.insert(
                name.clone(),
                SmallFile {
                    serial,
                    root,
                    length,
                },
            );
            group.bytes += charge;
            self.sibling_bytes += charge + overhead;
            self.sibling_bindings.insert((dir.0, serial), (dir.1, name));
        }
        self.sibling_bytes
    }

    fn group_charge(&self, dir: Binding) -> usize {
        if self.sibling_groups.contains_key(&dir) {
            0
        } else {
            SIBLING_GROUP_CHARGE
        }
    }

    /// Advances a known binding when its payload is served from memory.
    pub(crate) fn note_small_file_read(&mut self, binding: Binding) {
        let Some((parent, name)) = self.sibling_bindings.get(&binding).cloned() else {
            self.last_dir = None;
            return;
        };
        let dir = (binding.0, parent);
        if let Some(group) = self.sibling_groups.get_mut(&dir) {
            if !group.sequential(&name) && group.last.as_ref() != Some(&name) {
                group.ramp = SIBLING_RAMP_START;
            }
            group.last = Some(name);
        }
        self.last_dir = Some(dir);
        self.touch_dir(dir);
    }

    /// Plans a bounded batch for a sequential read of a known binding.
    /// The demanded object is first and each object ID appears once even
    /// when distinct sibling names share an identical payload.
    pub(crate) fn plan_sibling_batch(
        &mut self,
        binding: Binding,
        max_bytes: u64,
        is_cached: impl Fn(ObjectId) -> bool,
    ) -> Vec<ObjectId> {
        let Some((parent, name)) = self.sibling_bindings.get(&binding).cloned() else {
            self.last_dir = None;
            return Vec::new();
        };
        let dir = (binding.0, parent);
        let carried_ramp = self
            .last_dir
            .filter(|prev| *prev != dir && prev.0 == dir.0)
            .and_then(|prev| self.sibling_groups.get(&prev))
            .filter(|prev| {
                prev.entries.len() >= 2
                    && prev.entries.last_key_value().map(|(name, _)| name) == prev.last.as_ref()
            })
            .map(|prev| prev.ramp);

        self.last_dir = Some(dir);
        self.touch_dir(dir);
        let Some(group) = self.sibling_groups.get_mut(&dir) else {
            return Vec::new();
        };
        let sequential = group.sequential(&name);
        let inherited = carried_ramp
            .filter(|_| group.entries.first_key_value().map(|(first, _)| first) == Some(&name));
        group.last = Some(name.clone());
        let count = if sequential {
            group.ramp
        } else if let Some(ramp) = inherited {
            ramp
        } else {
            group.ramp = SIBLING_RAMP_START;
            return Vec::new();
        };
        group.ramp = if count == SIBLING_RAMP_START {
            SIBLING_RAMP_MID
        } else {
            SIBLING_RAMP_MAX
        };
        let budget = SIBLING_PREFETCH_BYTES.min(max_bytes);
        let mut ids = Vec::with_capacity(count);
        let mut distinct = BTreeSet::new();
        let mut bytes = 0_u64;
        for (_, entry) in group.entries.range(name..).take(count) {
            if !ids.is_empty() && is_cached(entry.root) || !distinct.insert(entry.root) {
                continue;
            }
            let width = entry.length + WHOLE_FILE_CANONICAL_OVERHEAD as u64;
            if bytes + width > budget {
                break;
            }
            bytes += width;
            ids.push(entry.root);
        }
        ids
    }

    /// Remembers directory regular-file siblings up to [`ASYNC_SIBLING_MAX_BYTES`]
    /// for remote PG async prefetch (#384), strictly bounded to [`ASYNC_MAX_DIRS`].
    pub(crate) fn remember_async_siblings(
        &mut self,
        dir: Binding,
        window: &[(Arc<[u8]>, u64, ObjectId, u64)],
        unused_evictions: u64,
    ) {
        self.async_epoch = self.async_epoch.saturating_add(1);
        let epoch = self.async_epoch;
        if !self.async_dirs.contains_key(&dir) && self.async_dirs.len() >= ASYNC_MAX_DIRS {
            if let Some(oldest) = self
                .async_dirs
                .iter()
                .min_by_key(|(_, cohort)| cohort.last_use)
                .map(|(k, _)| *k)
            {
                if let Some(removed) = self.async_dirs.remove(&oldest) {
                    for entry in removed.entries.values() {
                        self.async_bindings.remove(&(oldest.0, entry.serial));
                    }
                }
            }
        }
        let cohort = self
            .async_dirs
            .entry(dir)
            .or_insert_with(|| AsyncDirCohort {
                entries: BTreeMap::new(),
                opened_distinct: BTreeSet::new(),
                enqueued_roots: BTreeSet::new(),
                last_use: epoch,
                prefetched_files: 0,
                evictions_baseline: unused_evictions,
                paused: false,
            });
        cohort.last_use = epoch;
        for (name, serial, root, length) in window {
            if *length == 0 || *length > ASYNC_SIBLING_MAX_BYTES || cohort.entries.len() >= 128 {
                continue;
            }
            if cohort.entries.contains_key(name) {
                continue;
            }
            cohort.entries.insert(
                name.clone(),
                SmallFile {
                    serial: *serial,
                    root: *root,
                    length: *length,
                },
            );
            self.async_bindings
                .insert((dir.0, *serial), (dir.1, name.clone()));
        }
    }

    /// Plans a foreground `read_siblings` batch for medium/small files (<= 128 KiB)
    /// in a remote PG Store (#384), relaxing strict lexicographical adjacency after
    /// 2 distinct files are read in the same directory so build tools (`make`/`gcc`)
    /// collapse serial RTTs into a single batched PG query with zero extra connections.
    pub(crate) fn plan_pg_medium_sibling_batch(
        &mut self,
        binding: Binding,
        demanded: ObjectId,
        max_bytes: u64,
        unused_evictions: u64,
        is_cached: impl Fn(ObjectId) -> bool,
    ) -> Vec<ObjectId> {
        let Some((parent, name)) = self.async_bindings.get(&binding).cloned() else {
            return Vec::new();
        };
        let dir = (binding.0, parent);
        self.async_epoch = self.async_epoch.saturating_add(1);
        let epoch = self.async_epoch;
        let Some(cohort) = self.async_dirs.get_mut(&dir) else {
            return Vec::new();
        };
        cohort.last_use = epoch;
        if cohort.opened_distinct.len() < 16 {
            cohort.opened_distinct.insert(name.clone());
        }
        let current_len = cohort.entries.get(&name).map_or(0, |e| e.length);
        if current_len == 0 || current_len > PG_MEDIUM_SIBLING_MAX_BYTES {
            return Vec::new();
        }
        if cohort.opened_distinct.len() < 2 || cohort.paused {
            return Vec::new();
        }
        if cohort.prefetched_files >= 8
            && unused_evictions.saturating_sub(cohort.evictions_baseline)
                >= ASYNC_CIRCUIT_BREAKER_EVICTIONS
        {
            cohort.paused = true;
            return Vec::new();
        }
        let budget = PG_MEDIUM_WAVE_BYTES.min(max_bytes);
        let mut ids = vec![demanded];
        let mut seen = BTreeSet::from([demanded]);
        let mut bytes = current_len + WHOLE_FILE_CANONICAL_OVERHEAD as u64;
        let after = cohort.entries.range::<[u8], _>((
            std::ops::Bound::Excluded(name.as_ref()),
            std::ops::Bound::Unbounded,
        ));
        let before = cohort.entries.range::<[u8], _>((
            std::ops::Bound::Unbounded,
            std::ops::Bound::Excluded(name.as_ref()),
        ));
        for (_, entry) in after.chain(before) {
            if entry.length == 0
                || entry.length > PG_MEDIUM_SIBLING_MAX_BYTES
                || is_cached(entry.root)
                || !seen.insert(entry.root)
            {
                continue;
            }
            let width = entry.length + WHOLE_FILE_CANONICAL_OVERHEAD as u64;
            if bytes + width > budget {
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

    /// Plans bounded async sibling prefetch for large chunked files (>= 512 KiB)
    /// after at least 3 distinct large files in the same directory have been read (#384).
    /// Deduplicates already-enqueued roots and caps lookahead to 2 files (4 MiB).
    pub(crate) fn plan_async_siblings(
        &mut self,
        binding: Binding,
        unused_evictions: u64,
        is_cached: impl Fn(ObjectId) -> bool,
    ) -> AsyncPrefetchPlan {
        let Some((parent, name)) = self.async_bindings.get(&binding).cloned() else {
            return AsyncPrefetchPlan::default();
        };
        let dir = (binding.0, parent);
        self.async_epoch = self.async_epoch.saturating_add(1);
        let epoch = self.async_epoch;
        let Some(cohort) = self.async_dirs.get_mut(&dir) else {
            return AsyncPrefetchPlan::default();
        };
        cohort.last_use = epoch;
        if cohort.opened_distinct.len() < 16 {
            cohort.opened_distinct.insert(name.clone());
        }
        let current_len = cohort.entries.get(&name).map_or(0, |entry| entry.length);
        if current_len < ASYNC_LARGE_FILE_MIN_BYTES || cohort.paused {
            return AsyncPrefetchPlan::default();
        }
        // Require at least 3 distinct large files read in this directory
        // before speculating siblings, preventing amplification on 2% reads.
        if cohort.opened_distinct.len() < 3 {
            return AsyncPrefetchPlan::default();
        }
        if cohort.prefetched_files >= 8
            && unused_evictions.saturating_sub(cohort.evictions_baseline)
                >= ASYNC_CIRCUIT_BREAKER_EVICTIONS
        {
            cohort.paused = true;
            return AsyncPrefetchPlan::default();
        }

        let mut plan = AsyncPrefetchPlan::default();
        let max_files = 2;
        let mut bytes = 0_u64;
        for (_, entry) in cohort.entries.range::<[u8], _>((
            std::ops::Bound::Excluded(name.as_ref()),
            std::ops::Bound::Unbounded,
        )) {
            if entry.length < ASYNC_LARGE_FILE_MIN_BYTES
                || is_cached(entry.root)
                || !cohort.enqueued_roots.insert(entry.root)
            {
                continue;
            }
            if bytes + entry.length > ASYNC_LARGE_WAVE_BYTES && !plan.files.is_empty() {
                break;
            }
            bytes += entry.length;
            plan.files.push((entry.root, entry.length));
            if plan.files.len() >= max_files {
                break;
            }
        }
        cohort.prefetched_files = cohort
            .prefetched_files
            .saturating_add(plan.files.len() as u64);
        plan
    }
}
