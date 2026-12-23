//! Sequential read-ahead streams (#97/#272) and directory-keyed small-file
//! sibling prefetch groups (#288 A2), kept alongside the shared cache allowance.
use layerfs_content::{policy::WHOLE_FILE_CANONICAL_OVERHEAD, ObjectId};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

/// Small-file sibling prefetch bounds (#288 A2, disjoint from chunked read-ahead).
pub(crate) const SIBLING_SMALL_FILE_MAX_BYTES: u64 = 8 * 1024;
const SIBLING_ENTRY_CHARGE: usize = 192;
const SIBLING_GROUP_CHARGE: usize = 256;
pub(crate) const SIBLING_BUDGET_DIVISOR: usize = 16;
pub(crate) const SIBLING_RAMP_START: usize = 8;
const SIBLING_RAMP_MID: usize = 32;
const SIBLING_RAMP_MAX: usize = 128;
pub(crate) const SIBLING_PREFETCH_BYTES: u64 = 1024 * 1024;
pub(crate) const SIBLING_PREFETCH_MIN_CACHE: usize = 4 * 1024 * 1024;

/// Identity of one followed sequential read-ahead stream across lock periods.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct StreamId {
    pub(crate) root: ObjectId,
    pub(crate) generation: u64,
}

/// One followed stream: a read of content `root` that starts at `next`
/// continues it, and once a read-ahead window `from..until` is active,
/// in-window concurrent reads also match it.
#[derive(Clone, Copy)]
struct Ahead {
    id: StreamId,
    from: u64,
    next: u64,
    until: u64,
    failed: bool,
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

/// The sequential streams one cache allowance follows, least recently read
/// first. They live with the cache, not with a client: the daemon gives each
/// kernel request its own operation client, so a stream must outlive the
/// client that read it (layerfs-project #97).
#[derive(Default)]
pub(crate) struct Streams {
    ahead: Vec<Ahead>,
    next_generation: u64,
    sibling_groups: BTreeMap<Binding, SiblingGroup>,
    sibling_lru: BTreeMap<(u64, Binding), ()>,
    /// A singly linked inode's parent and name, within its own base.
    sibling_bindings: BTreeMap<Binding, (u64, Arc<[u8]>)>,
    last_dir: Option<Binding>,
    sibling_bytes: usize,
    sibling_epoch: u64,
}
impl Streams {
    /// Records a read of `start..end` of `root` and returns `(id, until, failed)`
    /// when it continues an existing stream.
    pub(crate) fn follow(
        &mut self,
        root: ObjectId,
        start: u64,
        end: u64,
        most: usize,
    ) -> Option<(StreamId, u64, bool)> {
        let found = self
            .ahead
            .iter()
            .position(|last| {
                last.id.root == root
                    && last.from < last.until
                    && start >= last.from
                    && end <= last.until
            })
            .or_else(|| {
                self.ahead
                    .iter()
                    .position(|last| last.id.root == root && start == last.next)
            });
        let prior = found.map(|index| self.ahead.remove(index));
        let (id, from, next, until, failed) = match prior {
            Some(prev) => (
                prev.id,
                prev.from,
                prev.next.max(end),
                prev.until.max(end),
                prev.failed && end <= prev.until,
            ),
            None => {
                self.next_generation = self.next_generation.wrapping_add(1);
                (
                    StreamId {
                        root,
                        generation: self.next_generation,
                    },
                    end,
                    end,
                    end,
                    false,
                )
            }
        };
        self.ahead.push(Ahead {
            id,
            from,
            next,
            until,
            failed,
        });
        let excess = self.ahead.len().saturating_sub(most.max(1));
        self.ahead.drain(..excess);
        prior.map(|prev| (prev.id, prev.until, prev.failed))
    }
    /// Whether `stream` is still active, unfailed, and still at `expected_until`.
    pub(crate) fn can_schedule(&self, stream: StreamId, expected_until: u64) -> bool {
        self.ahead
            .iter()
            .any(|ahead| ahead.id == stream && !ahead.failed && ahead.until == expected_until)
    }
    /// Records that `stream` has fetched (or planned) `from..until`, if it is
    /// still tracked.
    pub(crate) fn fetched(&mut self, stream: StreamId, from: u64, until: u64) {
        if let Some(ahead) = self.ahead.iter_mut().find(|ahead| ahead.id == stream) {
            if ahead.from == ahead.until {
                ahead.from = from;
            } else {
                ahead.from = ahead.from.max(from);
            }
            ahead.until = ahead.until.max(until);
            ahead.from = ahead.from.min(ahead.until);
        }
    }
    /// Marks `stream` as having failed its read-ahead so no background
    /// lookahead retries it before `until`.
    pub(crate) fn mark_failed(&mut self, stream: StreamId, planned: u64) {
        if let Some(ahead) = self
            .ahead
            .iter_mut()
            .find(|ahead| ahead.id == stream && ahead.until == planned)
        {
            ahead.failed = true;
        }
    }
    /// Rolls back a failed background read-ahead on `stream` so the foreground
    /// read demands the range synchronously and surfaces the exact error.
    pub(crate) fn failed(&mut self, stream: StreamId, planned: u64, rollback: u64) {
        if let Some(ahead) = self
            .ahead
            .iter_mut()
            .find(|ahead| ahead.id == stream && ahead.until == planned)
        {
            ahead.until = ahead.until.min(rollback);
            ahead.from = ahead.from.min(ahead.until);
            ahead.failed = true;
        }
    }
    /// The stream that continued with a read-ahead planned up to `planned`
    /// fetched only up to `stop`.
    pub(crate) fn stopped(&mut self, stream: StreamId, planned: u64, read: u64, stop: u64) {
        if let Some(ahead) = self
            .ahead
            .iter_mut()
            .find(|ahead| ahead.id == stream && ahead.until == planned && ahead.next >= read)
        {
            ahead.until = ahead.until.min(stop);
            ahead.from = ahead.from.min(ahead.until);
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
}
