//! Sequential read-ahead streams (#97/#272) and directory-keyed small-file
//! sibling prefetch groups (#288 A2), kept alongside the shared cache allowance.
use layerfs_content::ObjectId;
use std::collections::BTreeMap;

/// Small-file sibling prefetch bounds (#288 A2, disjoint from chunked read-ahead).
pub(crate) const SIBLING_SMALL_FILE_MAX_BYTES: u64 = 8 * 1024;
pub(crate) const SIBLING_ENTRY_CHARGE: usize = 64;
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

struct SiblingGroup {
    /// Small regular files in directory listing order: `(content_root, len)`.
    entries: Vec<(ObjectId, u32)>,
    /// Index of each `content_root` inside `entries` for O(log n) lookup.
    positions: BTreeMap<ObjectId, usize>,
    /// Index in `entries` of the most recently read file in this directory.
    last_index: Option<usize>,
    /// Next speculative batch size (`8 -> 32 -> 128`); reset to `8` on any
    /// non-sequential read in this directory.
    ramp: usize,
    /// LRU epoch for directory-group eviction under the 1/16 budget.
    last_use: u64,
}
impl SiblingGroup {
    fn new(epoch: u64) -> Self {
        Self {
            entries: Vec::new(),
            positions: BTreeMap::new(),
            last_index: None,
            ramp: SIBLING_RAMP_START,
            last_use: epoch,
        }
    }
}

/// The sequential streams one cache allowance follows, least recently read
/// first. They live with the cache, not with a client: the daemon gives each
/// kernel request its own operation client, so a stream must outlive the
/// client that read it (layerfs-project #97).
#[derive(Default)]
pub(crate) struct Streams {
    ahead: Vec<Ahead>,
    sibling_groups: BTreeMap<ObjectId, SiblingGroup>,
    sibling_lru: BTreeMap<(u64, ObjectId), ()>,
    /// Reverse index `file_root -> latest directory content_root`.
    file_to_dir: BTreeMap<ObjectId, ObjectId>,
    /// Directory of the most recent small-file read (checked first when the
    /// same `file_root` appears in multiple directories).
    last_dir: Option<ObjectId>,
    sibling_entries: usize,
    sibling_epoch: u64,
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
    fn touch_dir(&mut self, dir: ObjectId) {
        self.sibling_epoch = self.sibling_epoch.saturating_add(1);
        let epoch = self.sibling_epoch;
        if let Some(group) = self.sibling_groups.get_mut(&dir) {
            self.sibling_lru.remove(&(group.last_use, dir));
            group.last_use = epoch;
            self.sibling_lru.insert((epoch, dir), ());
        }
    }
    fn evict_dir(&mut self, dir: ObjectId) {
        if let Some(group) = self.sibling_groups.remove(&dir) {
            self.sibling_lru.remove(&(group.last_use, dir));
            self.sibling_entries = self.sibling_entries.saturating_sub(group.entries.len());
            for (id, _) in group.entries {
                if self.file_to_dir.get(&id) == Some(&dir) {
                    self.file_to_dir.remove(&id);
                }
            }
            if self.last_dir == Some(dir) {
                self.last_dir = None;
            }
        }
    }
    /// Merges one listing window of `(file_root, len)` into the group keyed by
    /// `dir_root`, bounded by `max_entries` (`capacity / 16 / 64`). Returns the
    /// updated total byte charge (`sibling_entries * 64`).
    pub(crate) fn remember_directory_siblings(
        &mut self,
        dir_root: ObjectId,
        window: &[(ObjectId, u64)],
        max_entries: usize,
    ) -> usize {
        if max_entries == 0 {
            return self.sibling_entries * SIBLING_ENTRY_CHARGE;
        }
        let mut small = Vec::new();
        for &(id, len) in window {
            if len > 0 && len <= SIBLING_SMALL_FILE_MAX_BYTES {
                small.push((id, len as u32));
            }
        }
        if small.is_empty() {
            return self.sibling_entries * SIBLING_ENTRY_CHARGE;
        }
        self.sibling_epoch = self.sibling_epoch.saturating_add(1);
        let epoch = self.sibling_epoch;
        let group = self
            .sibling_groups
            .entry(dir_root)
            .or_insert_with(|| SiblingGroup::new(epoch));
        self.sibling_lru.remove(&(group.last_use, dir_root));
        group.last_use = epoch;
        self.sibling_lru.insert((epoch, dir_root), ());

        for (id, len) in small {
            if group.positions.contains_key(&id) {
                continue;
            }
            let pos = group.entries.len();
            group.entries.push((id, len));
            group.positions.insert(id, pos);
            self.file_to_dir.insert(id, dir_root);
            self.sibling_entries = self.sibling_entries.saturating_add(1);
        }

        while self.sibling_entries > max_entries {
            let victim = self
                .sibling_lru
                .keys()
                .find(|(_, d)| *d != dir_root)
                .map(|(_, d)| *d);
            if let Some(victim) = victim {
                self.evict_dir(victim);
            } else {
                let excess = self.sibling_entries - max_entries;
                if let Some(group) = self.sibling_groups.get_mut(&dir_root) {
                    let drop_n = excess.min(group.entries.len());
                    for (id, _) in group.entries.drain(..drop_n) {
                        if self.file_to_dir.get(&id) == Some(&dir_root) {
                            self.file_to_dir.remove(&id);
                        }
                    }
                    group.positions.clear();
                    for (idx, (id, _)) in group.entries.iter().enumerate() {
                        group.positions.insert(*id, idx);
                    }
                    group.last_index = group.last_index.and_then(|i| i.checked_sub(drop_n));
                    self.sibling_entries = self.sibling_entries.saturating_sub(drop_n);
                }
                break;
            }
        }
        self.sibling_entries * SIBLING_ENTRY_CHARGE
    }
    fn locate_dir(&self, root: ObjectId) -> Option<ObjectId> {
        if let Some(last) = self.last_dir {
            if self
                .sibling_groups
                .get(&last)
                .is_some_and(|g| g.positions.contains_key(&root))
            {
                return Some(last);
            }
        }
        self.file_to_dir.get(&root).copied()
    }
    /// Advances sequential tracking when `root` is served from cache (so a
    /// prefetched hit keeps the directory cursor moving for the next miss).
    pub(crate) fn note_small_file_read(&mut self, root: ObjectId) {
        let Some(dir) = self.locate_dir(root) else {
            return;
        };
        let Some(group) = self.sibling_groups.get_mut(&dir) else {
            return;
        };
        let Some(&idx) = group.positions.get(&root) else {
            return;
        };
        let sequential = group.last_index.is_some_and(|prev| idx == prev + 1);
        if !sequential && group.last_index != Some(idx) {
            group.ramp = SIBLING_RAMP_START;
        }
        group.last_index = Some(idx);
        self.last_dir = Some(dir);
        self.touch_dir(dir);
    }
    /// Plans a sibling batch when `root` is uncached and continues a sequential
    /// walk in its directory group (`8 -> 32 -> 128`, `<= 1 MiB`). Returns an
    /// empty vector on the first file or any non-sequential read (resetting the
    /// group's ramp to `8`).
    pub(crate) fn plan_sibling_batch(
        &mut self,
        root: ObjectId,
        max_bytes: u64,
        is_cached: impl Fn(ObjectId) -> bool,
    ) -> Vec<ObjectId> {
        let Some(dir) = self.locate_dir(root) else {
            return Vec::new();
        };
        let carried_ramp = self
            .last_dir
            .filter(|&prev| prev != dir)
            .and_then(|prev| self.sibling_groups.get(&prev))
            .filter(|prev| {
                prev.entries.len() >= 2 && prev.last_index == Some(prev.entries.len() - 1)
            })
            .map(|prev| prev.ramp);
        let (idx, sequential, k) = {
            let Some(group) = self.sibling_groups.get_mut(&dir) else {
                return Vec::new();
            };
            let Some(&idx) = group.positions.get(&root) else {
                return Vec::new();
            };
            let in_dir_seq = group.last_index.is_some_and(|prev| idx == prev + 1);
            let cross_dir_seq = idx == 0 && carried_ramp.is_some();
            let sequential = in_dir_seq || cross_dir_seq;
            group.last_index = Some(idx);
            let k = if sequential {
                let current = if in_dir_seq {
                    group.ramp
                } else {
                    carried_ramp.unwrap_or(SIBLING_RAMP_START)
                };
                group.ramp = match current {
                    SIBLING_RAMP_START => SIBLING_RAMP_MID,
                    _ => SIBLING_RAMP_MAX,
                };
                current
            } else {
                group.ramp = SIBLING_RAMP_START;
                0
            };
            (idx, sequential, k)
        };
        self.last_dir = Some(dir);
        self.touch_dir(dir);
        if !sequential || k == 0 {
            return Vec::new();
        }
        let Some(group) = self.sibling_groups.get(&dir) else {
            return Vec::new();
        };
        let end = idx.saturating_add(k).min(group.entries.len());
        let budget = SIBLING_PREFETCH_BYTES.min(max_bytes);
        let mut ids = Vec::with_capacity(end - idx);
        let mut bytes = 0_u64;
        for &(id, len) in &group.entries[idx..end] {
            if id != root && is_cached(id) {
                continue;
            }
            let len = u64::from(len);
            if !ids.is_empty() && bytes.saturating_add(len) > budget {
                break;
            }
            bytes = bytes.saturating_add(len);
            ids.push(id);
        }
        ids
    }
}
