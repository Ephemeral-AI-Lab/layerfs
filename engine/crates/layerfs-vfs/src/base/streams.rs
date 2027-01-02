//! Sequential read-ahead streams (#97/#272) and directory-keyed small-file
//! sibling prefetch groups (#288 A2), kept alongside the shared cache allowance.
use crate::base::runs::Runs;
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
/// reaches the end of the file instead (#413); a step shorter than this
/// leaves less than itself. The fold is `min(this, step / 4)`.
const LAST_STEP_FOLD: u64 = 1024 * 1024;
/// What a stream that began inside its file may have fetched at once (#412):
/// this many times what it has read, and at least [`LEAST_AHEAD`]. The steps
/// of a file read whole, 8 MiB after the second read of every place where a
/// build reads in its libraries, fetched 2.6 times what the build read. A
/// smaller least saves few bytes and makes the reads wait for more demands.
const EARNED: u64 = 2;
pub(crate) const LEAST_AHEAD: u64 = 256 * 1024;
/// Streams followed for each fetch that may run at once (#412), about 130
/// bytes each. A stream forgotten between two of its reads starts again and
/// waits for the Store at every read, as those of eight files read at once
/// did while four streams were followed.
const FOLLOWED: usize = 8;
/// A whole-file stream of a file no larger than this gets the short
/// read-ahead step while it has not served more than [`SHORT_SERVED`] (32 MiB
/// plus a margin for the kernel's read-ahead past the last read): a reader
/// that stops around 32 MiB wastes at most that step rather than most of a
/// window. A larger file, or a stream that has served past that, keeps the
/// full window step so a long read keeps the Store busy.
pub(crate) const SHORT_FILE: u64 = 64 * 1024 * 1024;
const SHORT_SERVED: u64 = 33 * 1024 * 1024;
pub(crate) const SHORT_STEP: u64 = 2 * 1024 * 1024;
/// At most this many streams are followed when the short-read step applies;
/// with more streams the shared room already cuts every step, and cutting it
/// again would spend more demands than the bytes saved are worth.
const SHORT_STREAMS: usize = 4;
/// The behind step for a whole-file stream of a file of at most [`SHORT_FILE`]
/// when the short-read step does not apply, and for a stream that began inside
/// its file: three quarters of a window. A whole-file stream of a larger file
/// keeps the window step.
const THREE_QUARTERS: u64 = 6 * 1024 * 1024;
/// Reads after which a stream no program goes on reading no longer takes
/// room from the others ([`Streams::share`], #412).
const RECENT_READS: u64 = 128;
/// Small-file sibling prefetch bounds (#288 A2, disjoint from chunked read-ahead).
pub(crate) const SIBLING_SMALL_FILE_MAX_BYTES: u64 = 8 * 1024;
const SIBLING_ENTRY_CHARGE: usize = 192;
const SIBLING_GROUP_CHARGE: usize = 256;
pub(crate) const SIBLING_BUDGET_DIVISOR: usize = 16;
pub(crate) const SIBLING_RAMP_START: usize = 8;
const SIBLING_RAMP_MID: usize = 32;
pub(crate) const SIBLING_RAMP_MAX: usize = 128;
pub(crate) const SIBLING_PREFETCH_BYTES: u64 = 1024 * 1024;
pub(crate) const SIBLING_PREFETCH_MIN_CACHE: usize = 4 * 1024 * 1024;

/// Whose reads and fetches these are: the closing token of the Workspace
/// they demand under, by the flag it sets when the Workspace starts to close;
/// none for a client without a fresh source. Every Workspace has its own
/// closing token, pooled readers are lent per demand, and the cache is
/// shared, so a stream, its fetch and its walk belong to one Workspace: no
/// Workspace continues, waits for, cancels or cuts short what another's does.
/// Two that read the same content at once may both fetch it, unless the cache
/// already has it, as two always did (#413). Only the allowance is common: a
/// full table forgets the least recently read stream, whoever's it is, and
/// many streams share its room, whoever reads them (#412).
#[derive(Clone, Default)]
pub(crate) struct Owner(pub(crate) Option<Arc<AtomicBool>>);
impl Owner {
    fn closing(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|closing| closing.load(Ordering::Acquire))
    }
}
impl PartialEq for Owner {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Some(own), Some(other)) => Arc::ptr_eq(own, other),
            (None, None) => true,
            _ => false,
        }
    }
}

/// One followed stream: a read by `owner` of content `root` that starts at
/// `next` continues it. `begin` is where its first read started (#412).
/// `until` is how far it has fetched: the planned end of
/// its last read-ahead, lowered to where that read-ahead stopped once it
/// succeeded. `ended` once it reached the end of the file, and `at` counts
/// the reads until its last one (#412). `continued` once a read continued it;
/// `fetching` is its last fetch, inside a read or behind it (#413).
struct Ahead {
    owner: Owner,
    root: ObjectId,
    begin: u64,
    ended: bool,
    at: u64,
    next: u64,
    until: u64,
    continued: bool,
    fetching: Option<Arc<Fetching>>,
}
impl Ahead {
    /// Most bytes one fetch may bring ahead of this stream's reads, within
    /// the limits every stream has. One that began at the start of its file
    /// is taken for a program that reads the file whole and has only those
    /// limits. A build reads inside its libraries, in thousands of places,
    /// mostly one to three reads each: such a stream has what it earned (#412).
    fn earned(&self) -> u64 {
        if self.begin == 0 {
            return u64::MAX;
        }
        let read = self.next.saturating_sub(self.begin);
        LEAST_AHEAD.max(read.saturating_mul(EARNED))
    }
}

/// The part of its bytes that each fetch may have now (#412): `.0 / .1`.
#[derive(Clone, Copy)]
struct Share(u64, u64);
impl Share {
    /// Of `size`, at least [`LEAST_AHEAD`].
    fn of(self, size: u64) -> u64 {
        (size.saturating_mul(self.0) / self.1).max(LEAST_AHEAD)
    }
}

/// What one fetch may bring ahead of a stream's reads (#412).
#[derive(Clone, Copy)]
pub(crate) struct Allowed {
    share: Share,
    earned: u64,
}
impl Allowed {
    /// Of `size`: the stream's share of what it has earned.
    pub(crate) fn of(self, size: u64) -> u64 {
        self.share.of(size.min(self.earned))
    }
    /// The same for a client that fetches every window inside a read. It
    /// keeps whole windows, not the stream's earned step: its read waits for
    /// the fetch itself, while a mounted client has a fresh source and
    /// fetches behind its reads.
    pub(crate) fn window(self, size: u64) -> u64 {
        self.share.of(size)
    }
}

/// One read-ahead running for a stream (#413), in the background or inside
/// the read that continues it: the range it fetches, whether its stream was
/// dropped or its Workspace is closing (a background one then demands nothing
/// more), and its end, which the reads of that range wait for.
pub(crate) struct Fetching {
    pub(crate) range: Range<u64>,
    cancelled: AtomicBool,
    owner: Owner,
    done: Mutex<bool>,
    ended: Condvar,
}
impl Fetching {
    fn new(owner: Owner, range: Range<u64>) -> Arc<Self> {
        Arc::new(Self {
            range,
            cancelled: AtomicBool::new(false),
            owner,
            done: Mutex::new(false),
            ended: Condvar::new(),
        })
    }
    /// Whether its stream was dropped or its Workspace is closing.
    pub(crate) fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire) || self.owner.closing()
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
    /// runs when either drops its fetch, even by a panic). It demands a
    /// bounded number of bytes, but its time is its Store connection's, which
    /// has no limit of its own: the waiting read's own Workspace's, never
    /// another Workspace's ([`Streams::running_over`]). A read never waits
    /// for a fetch it runs itself: it takes the fetches to wait for before it
    /// registers its own.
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
/// first, whichever Workspace's they are. They live with the cache, not with a
/// client: the daemon gives each kernel request its own operation client, so
/// a stream must outlive the client that read it (layerfs-project #97).
#[derive(Default)]
pub(crate) struct Streams {
    ahead: Vec<Ahead>,
    /// Reads recorded so far (#412).
    reads: u64,
    /// Fetches still running, with their content roots: those behind the
    /// reads, which start only while fewer run in all than the allowance has
    /// places (one per two windows), and the ones reads run inline, even over
    /// one of the same stream (#413).
    running: Vec<(ObjectId, Arc<Fetching>)>,
    /// Mapping walks kept for the reads that continue them, least recently
    /// kept first: at most one per place (#413).
    walks: VecDeque<(Owner, ObjectId, ReadStream)>,
    sibling_groups: BTreeMap<Binding, SiblingGroup>,
    sibling_lru: BTreeMap<(u64, Binding), ()>,
    /// A singly linked inode's parent and name, within its own base.
    sibling_bindings: BTreeMap<Binding, (u64, Arc<[u8]>)>,
    /// The folder of the small file read last. Reading a file that is not
    /// remembered here, a larger one say, leaves it: a walk over folders reads
    /// those as well (#412).
    last_dir: Option<Binding>,
    sibling_bytes: usize,
    sibling_epoch: u64,
    pub(crate) runs: Runs,
}
impl Streams {
    /// Records a read by `owner` of `start..end` of `root`. When it continues
    /// a stream: how far that had fetched, whether this is the first read to
    /// continue it, and how much one fetch may bring ahead of it now, with
    /// steps of `step` in a file of `length`. [`FOLLOWED`] streams are kept
    /// for each of the `most` fetches that may run at once.
    /// Drops cursors and kept walks whose owners are closing (cancelling any
    /// attached fetch) and reports whether `owner` is still open.
    fn prune_live(&mut self, owner: &Owner) -> bool {
        self.prune_closed();
        !owner.closing()
    }
    fn prune_closed(&mut self) {
        self.ahead.retain(|s| {
            if !s.owner.closing() {
                return true;
            }
            if let Some(f) = &s.fetching {
                f.cancel();
            }
            false
        });
        self.walks.retain(|(o, _, _)| !o.closing());
    }
    /// Records a read by `owner` of `start..end` of `root`. Returns whether it
    /// continued a followed stream and, when an inline read-ahead is needed,
    /// `(until, first, allowed)`. Closed owners never create cursors.
    pub(crate) fn follow(
        &mut self,
        owner: &Owner,
        root: ObjectId,
        (start, end, length): (u64, u64, u64),
        (step, most, avail_room): (u64, usize, u64),
        has_fresh: bool,
    ) -> (bool, Option<(u64, bool, Allowed)>) {
        if !self.prune_live(owner) {
            return (false, None);
        }
        self.reads += 1;
        let found = self
            .ahead
            .iter()
            .position(|last| last.owner == *owner && last.root == root && last.next == start);
        let previous = found.map(|index| self.ahead.remove(index));
        let followed = previous.as_ref().map(|last| (last.until, !last.continued));
        self.ahead.push(Ahead {
            owner: owner.clone(),
            root,
            begin: previous.as_ref().map_or(start, |last| last.begin),
            ended: end >= length,
            at: self.reads,
            next: end,
            until: followed.map_or(end, |(until, _)| until.max(end)),
            continued: previous.is_some(),
            fetching: previous.and_then(|last| last.fetching),
        });
        let excess = self.ahead.len().saturating_sub(FOLLOWED * most.max(1));
        // A stream this Workspace drops of its own cancels its background
        // fetch. Another Workspace's fetch ends as it would have: what it
        // brings is still that Workspace's to read.
        for dropped in self.ahead.drain(..excess) {
            if let Some(fetching) = dropped.fetching.filter(|_| dropped.owner == *owner) {
                fetching.cancel();
            }
        }
        let Some((until, first)) = followed else {
            return (false, None);
        };
        if end <= until || (has_fresh && until > start && self.running.len() < most) {
            return (true, None);
        }
        let share = self.share(step, most, avail_room);
        let earned = self.ahead.last().map_or(LEAST_AHEAD, Ahead::earned);
        (true, Some((until, first, Allowed { share, earned })))
    }
    /// The part of its earned step that each stream gets now (#412, #1958):
    /// a solo stream keeps `Share(1, 1)` (already bounded by `2 * step <=
    /// avail_room` behind or one inline window `<= avail_room`). When multiple
    /// active streams exceed `base_room = step * most`, steps scale to
    /// `base_room.min(avail_room / 2) / (2 * wanted)`; when `active > 1` and
    /// `2 * wanted > avail_room`, steps scale to `avail_room / (2 * wanted)`,
    /// floored at [`LEAST_AHEAD`]. Streams at EOF, closed, or idle for
    /// [`RECENT_READS`] reads take no room.
    fn share(&self, step: u64, most: usize, avail_room: u64) -> Share {
        let goes_on = |stream: &&Ahead| {
            stream.continued && !stream.ended && self.reads - stream.at < RECENT_READS
        };
        let base_room = step.saturating_mul(most.max(1) as u64);
        let (mut active, mut wanted) = (0usize, 0u64);
        for stream in self.ahead.iter().filter(goes_on) {
            active += 1;
            wanted += stream.earned().min(step);
        }
        if wanted > base_room {
            Share(base_room.min(avail_room / 2), 2 * wanted)
        } else if active > 1 && 2 * wanted > avail_room {
            Share(avail_room, 2 * wanted)
        } else {
            Share(1, 1)
        }
    }
    /// `owner`'s fetches of `root` still running over any of `range`. Not
    /// another Workspace's: how long those take is not this one's to wait for.
    /// None for a client without a fresh source: it cannot tell its own from
    /// another Workspace's, so it waits for nothing, as before #413.
    pub(crate) fn running_over(
        &self,
        owner: &Owner,
        root: ObjectId,
        range: &Range<u64>,
    ) -> Vec<Arc<Fetching>> {
        if owner.0.is_none() {
            return Vec::new();
        }
        self.running
            .iter()
            .filter(|(of, fetching)| {
                *of == root
                    && fetching.owner == *owner
                    && fetching.range.start < range.end
                    && range.start < fetching.range.end
            })
            .map(|(_, fetching)| fetching.clone())
            .collect()
    }
    /// Starts the background fetch of `owner`'s stream of `root` that a read
    /// ending at `end` continued, when its last one has ended and less than
    /// `step` is fetched past `end`: `step` bytes from where it fetched (or
    /// from `end`), within the file's `length`. The stream then has less than
    /// two steps fetched past `end`, and a fetch starts as soon as the one
    /// before it ended and the reads passed it, so the reads never wait on an
    /// idle Store. At most `most` fetches run at once. None when nothing is
    /// to be fetched now. A step that would leave less than the step, at most
    /// 1 MiB, of the file reaches its end. A stream that began inside its file gets steps
    /// of what it has earned ([`Ahead::earned`]), and one among many its
    /// [`Self::share`] of that (#412).
    pub(crate) fn start_fetching(
        &mut self,
        owner: &Owner,
        root: ObjectId,
        end: u64,
        length: u64,
        (step, most, avail_room): (u64, usize, u64),
    ) -> Option<Arc<Fetching>> {
        if !self.prune_live(owner) || self.running.len() >= most.max(1) {
            return None;
        }
        let index = self.ahead.iter().position(|ahead| {
            ahead.owner == *owner && ahead.root == root && ahead.next == end && ahead.continued
        })?;
        let a = &self.ahead[index];
        let (begin, until, earned) = (a.begin, a.until, a.earned());
        if a.fetching.as_deref().is_some_and(Fetching::running) || until.max(end) >= length {
            return None;
        }
        let short = begin == 0
            && length <= SHORT_FILE
            && end.saturating_sub(begin) <= SHORT_SERVED
            && self.ahead.len() <= SHORT_STREAMS;
        let step = if short {
            step.min(SHORT_STEP)
        } else if begin != 0 || length <= SHORT_FILE {
            step.min(THREE_QUARTERS)
        } else {
            step
        };
        let share = self.share(step, most, avail_room);
        let step = share.of(step.min(earned));
        let ahead_by = until.saturating_sub(end);
        if (short && ahead_by > step) || (!short && ahead_by >= step) {
            return None;
        }
        let from = until.max(end);
        let mut through = from.saturating_add(step).min(length);
        if length.saturating_sub(through) < LAST_STEP_FOLD.min(step / 4) {
            through = length;
        }
        if from >= through {
            return None;
        }
        let fetching = Fetching::new(owner.clone(), from..through);
        let ahead = &mut self.ahead[index];
        ahead.until = through;
        ahead.fetching = Some(fetching.clone());
        self.running.push((root, fetching.clone()));
        Some(fetching)
    }
    /// The latest read's stream fetches `range` inside that read: it has
    /// fetched up to the range's end, and the fetch runs as the stream's
    /// until it is [`Self::ended`], so the reads of its range wait for it
    /// and no fetch behind them starts meanwhile (#413).
    pub(crate) fn fetch_inline(&mut self, root: ObjectId, range: Range<u64>) -> Arc<Fetching> {
        let last = self.ahead.last_mut();
        let owner = last.as_ref().map(|last| last.owner.clone());
        let fetching = Fetching::new(owner.unwrap_or_default(), range.clone());
        if let Some(last) = last {
            last.until = last.until.max(range.end);
            last.fetching = Some(fetching.clone());
        }
        self.running.push((root, fetching.clone()));
        fetching
    }
    /// A fetch ended: remove its running record, clear a cursor reference only
    /// when it still names this exact attempt, and prune closing hints.
    pub(crate) fn ended(&mut self, fetching: &Arc<Fetching>) {
        self.running
            .retain(|(_, running)| !Arc::ptr_eq(running, fetching));
        for ahead in &mut self.ahead {
            ahead.fetching.take_if(|c| Arc::ptr_eq(c, fetching));
        }
        self.prune_closed();
    }
    /// The walk kept by `owner`'s stream of `root` whose last read ended at
    /// `next`.
    pub(crate) fn take_walk(
        &mut self,
        owner: &Owner,
        root: ObjectId,
        next: u64,
    ) -> Option<ReadStream> {
        self.prune_live(owner).then_some(())?;
        let at = self
            .walks
            .iter()
            .position(|(by, of, walk)| by == owner && *of == root && walk.next() == next)?;
        self.walks.remove(at).map(|(_, _, walk)| walk)
    }
    /// Keeps `owner`'s `walk` of `root` for the read that continues it; the least
    /// recently kept walk beyond `most` is dropped. Closed owners drop theirs.
    pub(crate) fn keep_walk(
        &mut self,
        owner: &Owner,
        root: ObjectId,
        walk: ReadStream,
        most: usize,
    ) {
        if !self.prune_live(owner) {
            return;
        }
        self.walks.push_back((owner.clone(), root, walk));
        while self.walks.len() > most.max(1) {
            self.walks.pop_front();
        }
    }
    /// `owner`'s stream that a read of `root` ending at `read` continued, with a
    /// read-ahead planned up to `planned`, fetched only up to `stop`.
    pub(crate) fn stopped(
        &mut self,
        owner: &Owner,
        root: ObjectId,
        planned: u64,
        read: u64,
        stop: u64,
    ) {
        self.prune_closed();
        if let Some(ahead) = self.ahead.iter_mut().find(|ahead| {
            ahead.owner == *owner
                && ahead.root == root
                && ahead.until == planned
                && ahead.next >= read
        }) {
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
            if !is_small(length) || self.sibling_bindings.contains_key(&(dir.0, serial)) {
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
        self.runs.read(binding);
        let Some((parent, name)) = self.sibling_bindings.get(&binding).cloned() else {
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

    /// Plans a bounded batch for a sequential read of a known binding; nothing
    /// when its name is not remembered.
    /// The demanded object is first and each object ID appears once even
    /// when distinct sibling names share an identical payload.
    pub(crate) fn plan_sibling_batch(
        &mut self,
        binding: Binding,
        max_bytes: u64,
        is_cached: impl FnMut(ObjectId) -> bool,
    ) -> Option<Vec<ObjectId>> {
        self.runs.read(binding);
        let (parent, name) = self.sibling_bindings.get(&binding).cloned()?;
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
        let group = self.sibling_groups.get_mut(&dir)?;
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
            return Some(Vec::new());
        };
        group.ramp = if count == SIBLING_RAMP_START {
            SIBLING_RAMP_MID
        } else {
            SIBLING_RAMP_MAX
        };
        let files = group.entries.range(name..).take(count);
        let files = files.map(|(_, file)| (file.root, file.length));
        Some(batch(files, max_bytes, is_cached))
    }
}

/// Whether a file of `length` bytes is fetched with others: a small one, which
/// is not empty.
pub(crate) const fn is_small(length: u64) -> bool {
    length != 0 && length <= SIBLING_SMALL_FILE_MAX_BYTES
}

/// The objects one demand fetches for `files`, roots and lengths, the demanded
/// one first: each once, of the others those the cache lacks, at most
/// `max_bytes` and [`SIBLING_PREFETCH_BYTES`].
pub(crate) fn batch(
    files: impl Iterator<Item = (ObjectId, u64)>,
    max_bytes: u64,
    mut is_cached: impl FnMut(ObjectId) -> bool,
) -> Vec<ObjectId> {
    let budget = SIBLING_PREFETCH_BYTES.min(max_bytes);
    let mut ids = Vec::new();
    let mut distinct = BTreeSet::new();
    let mut bytes = 0_u64;
    for (root, length) in files {
        if !ids.is_empty() && is_cached(root) || !distinct.insert(root) {
            continue;
        }
        let width = length + WHOLE_FILE_CANONICAL_OVERHEAD as u64;
        if bytes + width > budget {
            break;
        }
        bytes += width;
        ids.push(root);
    }
    ids
}
