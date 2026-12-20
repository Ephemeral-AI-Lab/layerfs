//! Sequential read-ahead streams (#97/#272) and directory-keyed small-file
//! sibling prefetch groups (#288 A2), kept alongside the shared cache allowance.
use layerfs_content::file::mapping::ReadStream;
use layerfs_content::{policy::WHOLE_FILE_CANONICAL_OVERHEAD, ObjectId};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    ops::Range,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex, PoisonError,
    },
};

/// A step behind the reads that would leave less than this of its file
/// reaches the end of the file instead (#413).
const LAST_STEP_FOLD: u64 = 1024 * 1024;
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

/// One followed stream: a read of content `root` that starts at `next`
/// continues it. `until` is how far it has fetched: the planned end of its
/// last read-ahead, lowered to where that read-ahead stopped once it
/// succeeded. `continued` once a read continued it; `fetching` is its
/// background fetch, the last one started (#413).
struct Ahead {
    root: ObjectId,
    next: u64,
    until: u64,
    continued: bool,
    fetching: Option<Arc<Fetching>>,
}

/// One read-ahead running for a stream (#413), in the background or inside
/// the read that continues it: the range it fetches, whether its stream was
/// dropped (a background one then demands nothing more), and its end, which
/// the reads of that range wait for.
pub(crate) struct Fetching {
    pub(crate) range: Range<u64>,
    cancelled: AtomicBool,
    done: Mutex<bool>,
    ended: Condvar,
}
impl Fetching {
    fn new(range: Range<u64>) -> Arc<Self> {
        Arc::new(Self {
            range,
            cancelled: AtomicBool::new(false),
            done: Mutex::new(false),
            ended: Condvar::new(),
        })
    }
    /// Whether its stream was dropped.
    pub(crate) fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }
    fn running(&self) -> bool {
        !*self.done.lock().unwrap_or_else(PoisonError::into_inner)
    }
    /// The fetch ended, however it ended: its waiters go on.
    pub(crate) fn finish(&self) {
        *self.done.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.ended.notify_all();
    }
    /// Waits until the fetch has ended. Whoever runs it always ends it: its
    /// thread behind the reads, or the read that runs it inline (`finish`
    /// runs when either drops its fetch, even by a panic), and a fetch is
    /// one bounded Store demand. A read never waits for a fetch it runs
    /// itself: it takes the fetches to wait for before it registers its own.
    pub(crate) fn wait(&self) {
        let mut done = self.done.lock().unwrap_or_else(PoisonError::into_inner);
        while !*done {
            done = self
                .ended
                .wait(done)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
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
    /// Fetches still running, with their content roots: at most one per
    /// followed stream; as many in the background in all, and the ones
    /// reads run inline (#413).
    running: Vec<(ObjectId, Arc<Fetching>)>,
    /// Mapping walks kept for the reads that continue them, least recently
    /// kept first: at most one per followed stream (#413).
    walks: VecDeque<(ObjectId, ReadStream)>,
    sibling_groups: BTreeMap<Binding, SiblingGroup>,
    sibling_lru: BTreeMap<(u64, Binding), ()>,
    /// A singly linked inode's parent and name, within its own base.
    sibling_bindings: BTreeMap<Binding, (u64, Arc<[u8]>)>,
    last_dir: Option<Binding>,
    sibling_bytes: usize,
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
        let previous = found.map(|index| self.ahead.remove(index));
        let until = previous.as_ref().map(|last| last.until);
        self.ahead.push(Ahead {
            root,
            next: end,
            until: until.unwrap_or(end).max(end),
            continued: previous.is_some(),
            fetching: previous.and_then(|last| last.fetching),
        });
        let excess = self.ahead.len().saturating_sub(most.max(1));
        // A dropped stream cancels its background fetch.
        for dropped in self.ahead.drain(..excess) {
            if let Some(fetching) = dropped.fetching {
                fetching.cancel();
            }
        }
        until
    }
    /// The fetches of `root` still running over any of `range`.
    pub(crate) fn running_over(&self, root: ObjectId, range: &Range<u64>) -> Vec<Arc<Fetching>> {
        self.running
            .iter()
            .filter(|(of, fetching)| {
                *of == root && fetching.range.start < range.end && range.start < fetching.range.end
            })
            .map(|(_, fetching)| fetching.clone())
            .collect()
    }
    /// Fetches still running.
    pub(crate) fn running(&self) -> usize {
        self.running.len()
    }
    /// Starts the background fetch of the stream of `root` that a read
    /// ending at `end` continued, when it has none running and less than
    /// `step` fetched past `end`: `step` bytes from where it fetched (or
    /// from `end`), within the file's `length`. The stream then has less than
    /// two steps fetched past `end`, and a fetch starts as soon as the one
    /// before it ended and the reads passed it, so the reads never wait on an
    /// idle Store. At most `most` fetches run at once. None when nothing is
    /// to be fetched now. A step that would leave less than 1 MiB of the
    /// file reaches its end.
    pub(crate) fn start_fetching(
        &mut self,
        root: ObjectId,
        end: u64,
        length: u64,
        step: u64,
        most: usize,
    ) -> Option<Arc<Fetching>> {
        if self.running.len() >= most.max(1) {
            return None;
        }
        let ahead = self
            .ahead
            .iter_mut()
            .find(|ahead| ahead.root == root && ahead.next == end && ahead.continued)?;
        if ahead
            .fetching
            .as_ref()
            .is_some_and(|fetching| fetching.running())
            || ahead.until.saturating_sub(end) >= step
        {
            return None;
        }
        let from = ahead.until.max(end);
        let mut through = from.saturating_add(step).min(length);
        if length.saturating_sub(through) < LAST_STEP_FOLD {
            through = length;
        }
        if from >= through {
            return None;
        }
        ahead.until = through;
        let fetching = Fetching::new(from..through);
        ahead.fetching = Some(fetching.clone());
        self.running.push((root, fetching.clone()));
        Some(fetching)
    }
    /// The latest read's stream fetches `range` inside that read: it has
    /// fetched up to the range's end, and the fetch runs as the stream's
    /// until it is [`Self::ended`], so the reads of its range wait for it
    /// and no fetch behind them starts meanwhile (#413).
    pub(crate) fn fetch_inline(&mut self, root: ObjectId, range: Range<u64>) -> Arc<Fetching> {
        let fetching = Fetching::new(range.clone());
        if let Some(last) = self.ahead.last_mut() {
            last.until = last.until.max(range.end);
            last.fetching = Some(fetching.clone());
        }
        self.running.push((root, fetching.clone()));
        fetching
    }
    /// A fetch ended: it no longer runs.
    pub(crate) fn ended(&mut self, fetching: &Arc<Fetching>) {
        self.running
            .retain(|(_, running)| !Arc::ptr_eq(running, fetching));
    }
    /// The walk kept by the stream of `root` whose last read ended at `next`.
    pub(crate) fn take_walk(&mut self, root: ObjectId, next: u64) -> Option<ReadStream> {
        let at = self
            .walks
            .iter()
            .position(|(of, walk)| *of == root && walk.next() == next)?;
        self.walks.remove(at).map(|(_, walk)| walk)
    }
    /// Keeps `walk` of `root` for the read that continues it; the least
    /// recently kept walk beyond `most` is dropped.
    pub(crate) fn keep_walk(&mut self, root: ObjectId, walk: ReadStream, most: usize) {
        self.walks.push_back((root, walk));
        while self.walks.len() > most.max(1) {
            self.walks.pop_front();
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
}
