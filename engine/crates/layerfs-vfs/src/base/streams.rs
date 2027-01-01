//! Sequential read-ahead streams (#97/#272) and directory-keyed small-file
//! sibling prefetch groups (#288 A2), kept alongside the shared cache allowance.
use crate::base::runs::Runs;
use layerfs_content::file::mapping::ReadStream;
use layerfs_content::{policy::WHOLE_FILE_CANONICAL_OVERHEAD, ObjectId};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    ops::{
        Bound::{Excluded, Unbounded},
        Range,
    },
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex, PoisonError,
    },
};

/// A step behind the reads that would leave less than this of its file
/// reaches the end of the file instead (#413); a step shorter than this
/// leaves less than itself. The fold is `min(this, step)`.
const LAST_STEP_FOLD: u64 = 1024 * 1024;
/// What a stream that began inside its file may have fetched at once (#412):
/// this many times what it has read, and at least [`LEAST_AHEAD`]. The steps
/// of a file read whole, 8 MiB after the second read of every place where a
/// build reads in its libraries, fetched 2.6 times what the build read. A
/// smaller least saves few bytes and makes the reads wait for more demands.
const EARNED: u64 = 2;
const LEAST_AHEAD: u64 = 256 * 1024;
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
/// The largest file brought with others: what one READ serves from memory in
/// one piece. Larger files have a read-ahead of their own.
pub(crate) const SIBLING_SMALL_FILE_MAX_BYTES: u64 = 64 * 1024;
const SIBLING_ENTRY_CHARGE: usize = 232;
const SIBLING_GROUP_CHARGE: usize = 256;
pub(crate) const SIBLING_BUDGET_DIVISOR: usize = 16;
pub(crate) const SIBLING_RAMP_START: usize = 8;
pub(crate) const SIBLING_RAMP_MAX: usize = 128;
/// What a read that waits for the Store brings with its first batch, and how
/// many times what that one took with the next, up to [`SIBLING_PREFETCH_BYTES`].
/// A program that loads files from all over a tree asks for the one after its
/// last now and then: what that brings has to cost little more than that file.
/// Eight files of up to [`LEAST_WIDTH`]; none wider than 9 KiB.
const FIRST_STEP: u64 = 36 * 1024;
const STEPS: u64 = 8;
/// The part of a batch that one file brought may take.
const LARGEST_PART: u64 = 4;
const LEAST_WIDTH: u64 = 4 * 1024;
/// Folders a program came into from the one before, in a row, when its batches
/// go on into the next.
const WALKED_FOLDERS: u8 = 2;
/// Places kept where programs read small files, all Workspaces together: two
/// for each of their requests the kernel may have running.
const PLACES: usize = 32;
/// Folders one batch goes on into at most.
const BATCH_FOLDERS: usize = 256;
/// Folders that hold nothing unread, between a place and the folder its reads
/// come to next, at most.
const PASSED_FOLDERS: usize = 16;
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
    /// The batch that brings it, while no read came to it; 0 for none.
    batch: u32,
}

/// The small files of one folder whose names were looked at.
struct SiblingGroup {
    entries: BTreeMap<Arc<[u8]>, SmallFile>,
    /// Those no read and no batch came to yet.
    unread: BTreeSet<Arc<[u8]>>,
    /// The folder with small files a walk comes to after this one.
    next: Option<u64>,
    /// The one it comes to before.
    before: Option<u64>,
    /// The most a batch asked for from here took and was read for in this
    /// pass: where the next place in the folder begins.
    took: u64,
    last_use: u64,
    bytes: usize,
}
impl SiblingGroup {
    fn new(epoch: u64) -> Self {
        Self {
            entries: BTreeMap::new(),
            unread: BTreeSet::new(),
            next: None,
            before: None,
            took: 0,
            last_use: epoch,
            bytes: SIBLING_GROUP_CHARGE,
        }
    }
    /// A read comes to `name`.
    fn come_to(&mut self, name: &Arc<[u8]>) -> Option<SmallFile> {
        let first = self.unread.remove(name);
        let file = self.entries.get_mut(name)?;
        let found = *file;
        file.batch = 0;
        if !first && found.batch == 0 && self.unread.is_empty() {
            // Every file was read and this one left the cache: a new pass.
            let others = self.entries.keys().filter(|other| *other != name);
            self.unread = others.cloned().collect();
            self.took = 0;
        }
        Some(found)
    }
    /// The next file after `name`, or before it, that nobody came to.
    fn beyond(&self, name: &[u8], way: Way) -> Option<&Arc<[u8]>> {
        match way {
            Way::On => (self.unread.range::<[u8], _>((Excluded(name), Unbounded))).next(),
            Way::Back => (self.unread.range::<[u8], _>((Unbounded, Excluded(name)))).next_back(),
        }
    }
    /// Whether a read came to its last file, and it has another.
    fn read_to_end(&self) -> bool {
        let last = self.entries.last_key_value();
        let read = last.is_some_and(|(name, file)| file.batch == 0 && !self.unread.contains(name));
        read && self.entries.len() > 1
    }
    /// Adds to `batch` the files nobody came to after `name`, or before it. The
    /// last one it passed, and whether there is room for more.
    fn beside(
        &mut self,
        name: &[u8],
        way: Way,
        batch: &mut Batch,
        is_cached: &mut dyn FnMut(ObjectId) -> bool,
    ) -> (Option<Arc<[u8]>>, bool) {
        let mut passed = None;
        loop {
            let next = self.beyond(passed.as_deref().unwrap_or(name), way).cloned();
            let Some(next) = next else {
                return (passed, true);
            };
            if let Some(file) = self.entries.get_mut(&next) {
                // One the cache holds takes its room too: passed over further
                // ahead than that, it could be gone when its read comes.
                let width = width(file);
                if width > batch.room.min(batch.largest) {
                    return (passed, false);
                }
                batch.room -= width;
                if !is_cached(file.root) && batch.distinct.insert(file.root) {
                    batch.ids.push(file.root);
                    file.batch = batch.number;
                }
            }
            self.unread.remove(&next);
            passed = Some(next);
        }
    }
}
/// The order names go in, or against it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Way {
    On,
    Back,
}
/// How a read goes on from a place.
enum Step {
    /// It asks for the very next file, this way.
    Next(Way),
    /// It asks for the first file of a folder after the last one of the place's.
    Anew,
}
/// A batch being planned.
struct Batch {
    number: u32,
    ids: Vec<ObjectId>,
    distinct: BTreeSet<ObjectId>,
    room: u64,
    /// The widest file it takes.
    largest: u64,
}
/// A small file, by its folder and its name.
type Spot = (Binding, Arc<[u8]>);
/// Where a program reads small files: what its last read that waited for the
/// Store asked for and brought.
struct Place {
    asked: Spot,
    /// The files brought lie between these two.
    low: Spot,
    high: Spot,
    /// The way its reads go, once two of them told.
    way: Option<Way>,
    /// Folders they came into from the one before, in a row.
    walked: u8,
    /// Bytes its batch took; 0 when the file asked for came alone.
    took: u64,
    batch: u32,
    /// Files of the batch with the one asked for, and those a read came to.
    brought: usize,
    read: usize,
}
/// What a file takes of a batch. One of a few bytes costs the Store as much as
/// one of [`LEAST_WIDTH`].
fn width(file: &SmallFile) -> u64 {
    file.length.max(LEAST_WIDTH) + WHOLE_FILE_CANONICAL_OVERHEAD as u64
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
    /// The places read last, the latest first.
    places: VecDeque<Place>,
    /// Batches planned so far.
    batches: u32,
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
    pub(crate) fn follow(
        &mut self,
        owner: &Owner,
        root: ObjectId,
        (start, end, length): (u64, u64, u64),
        (step, most): (u64, usize),
    ) -> Option<(u64, bool, Allowed)> {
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
        let (until, first) = followed?;
        let share = self.share(step, most);
        let earned = self.ahead.last()?.earned();
        Some((until, first, Allowed { share, earned }))
    }
    /// The part of its earned step that each stream gets now (#412): all of
    /// it while the streams that programs go on reading have earned no more
    /// in all than `most` whole steps, as up to `most` files read whole have.
    /// More would push out of the cache what was fetched and not read yet, so
    /// all steps are then cut alike, to half of `most` whole ones in all:
    /// what was read lately takes room as well. A stream at the end of its
    /// file, or that none of the last [`RECENT_READS`] reads was of, takes no
    /// room.
    fn share(&self, step: u64, most: usize) -> Share {
        let goes_on = |stream: &&Ahead| {
            stream.continued && !stream.ended && self.reads - stream.at < RECENT_READS
        };
        let room = step.saturating_mul(most.max(1) as u64);
        let wanted = (self.ahead.iter().filter(goes_on))
            .map(|stream| stream.earned().min(step))
            .sum::<u64>();
        if wanted > room {
            Share(room, 2 * wanted)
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
    /// Fetches still running.
    pub(crate) fn running(&self) -> usize {
        self.running.len()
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
        (step, most): (u64, usize),
    ) -> Option<Arc<Fetching>> {
        if self.running.len() >= most.max(1) {
            return None;
        }
        let (short, begins_inside) = match self.ahead.iter().find(|ahead| {
            ahead.owner == *owner && ahead.root == root && ahead.next == end && ahead.continued
        }) {
            Some(ahead) => (
                ahead.begin == 0
                    && length <= SHORT_FILE
                    && end.saturating_sub(ahead.begin) <= SHORT_SERVED
                    && self.ahead.len() <= SHORT_STREAMS,
                ahead.begin != 0,
            ),
            None => (false, false),
        };
        let step = if short {
            step.min(SHORT_STEP)
        } else if begins_inside || length <= SHORT_FILE {
            step.min(THREE_QUARTERS)
        } else {
            step
        };
        let share = self.share(step, most);
        let ahead = self.ahead.iter_mut().find(|ahead| {
            ahead.owner == *owner && ahead.root == root && ahead.next == end && ahead.continued
        })?;
        let step = share.of(step.min(ahead.earned()));
        let ahead_by = ahead.until.saturating_sub(end);
        let waiting = if short {
            ahead_by > step
        } else {
            ahead_by >= step
        };
        if ahead
            .fetching
            .as_ref()
            .is_some_and(|fetching| fetching.running())
            || waiting
        {
            return None;
        }
        let from = ahead.until.max(end);
        let mut through = from.saturating_add(step).min(length);
        if length.saturating_sub(through) < LAST_STEP_FOLD.min(step) {
            through = length;
        }
        if from >= through {
            return None;
        }
        ahead.until = through;
        let fetching = Fetching::new(owner.clone(), from..through);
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
    /// A fetch ended: it no longer runs.
    pub(crate) fn ended(&mut self, fetching: &Arc<Fetching>) {
        self.running
            .retain(|(_, running)| !Arc::ptr_eq(running, fetching));
    }
    /// The walk kept by `owner`'s stream of `root` whose last read ended at
    /// `next`.
    pub(crate) fn take_walk(
        &mut self,
        owner: &Owner,
        root: ObjectId,
        next: u64,
    ) -> Option<ReadStream> {
        let at = self
            .walks
            .iter()
            .position(|(by, of, walk)| by == owner && *of == root && walk.next() == next)?;
        self.walks.remove(at).map(|(_, _, walk)| walk)
    }
    /// Keeps `owner`'s `walk` of `root` for the read that continues it; the least
    /// recently kept walk beyond `most` is dropped.
    pub(crate) fn keep_walk(
        &mut self,
        owner: &Owner,
        root: ObjectId,
        walk: ReadStream,
        most: usize,
    ) {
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
                    batch: 0,
                },
            );
            group.unread.insert(name.clone());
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
        let group = self.sibling_groups.get_mut(&dir);
        if let Some(file) = group.and_then(|group| group.come_to(&name)) {
            self.came(file.batch);
        }
        self.touch_dir(dir);
    }

    /// Plans what a read of a known binding that waits for the Store brings,
    /// the file asked for first; nothing when its name is not remembered.
    /// An object ID appears once even when sibling names share a payload.
    ///
    /// The first read at a place brings its file alone. One that asks for the
    /// very next file nobody came to, after the last batch or before it, brings
    /// [`FIRST_STEP`], the next such one [`STEPS`] times what that took, and so
    /// on: the rest of the folder, and from a place that came through
    /// [`WALKED_FOLDERS`] the folders after it. So does the first or the last
    /// file of another folder when the place came to the same end of its own. A
    /// batch ends before a file that would take [`LARGEST_PART`] of it alone. A
    /// place whose last batch was not read for three quarters starts again, and
    /// so does one where any other file is asked for.
    ///
    /// Several threads read one large folder from many places, each for a short
    /// while: what a batch of the folder took and was read for holds for the
    /// next place in it too.
    ///
    /// All it counts is the first read of each file (layerfs-project#461).
    pub(crate) fn plan_sibling_batch(
        &mut self,
        binding: Binding,
        max_bytes: u64,
        mut is_cached: impl FnMut(ObjectId) -> bool,
    ) -> Option<Vec<ObjectId>> {
        self.runs.read(binding);
        let (parent, name) = self.sibling_bindings.get(&binding).cloned()?;
        let here = ((binding.0, parent), name);
        self.touch_dir(here.0);
        let found = self.place_of(&here);
        let group = self.sibling_groups.get_mut(&here.0)?;
        let file = group.come_to(&here.1)?;
        self.came(file.batch);
        let place = found.and_then(|(at, next)| Some((self.places.remove(at)?, next?)));
        let place = place.filter(|(place, _)| 4 * place.read >= 3 * place.brought);
        self.batches = self.batches.wrapping_add(1).max(1);
        let mut next = Place {
            asked: here.clone(),
            low: here.clone(),
            high: here.clone(),
            way: None,
            walked: 0,
            took: 0,
            batch: self.batches,
            brought: 1,
            read: 1,
        };
        let mut ids = Vec::new();
        if let Some((place, step)) = place {
            let (way, walked, mut took) = match step {
                Step::Next(way) if place.asked.0 == here.0 => (way, place.walked, place.took),
                Step::Next(way) => (way, place.walked.saturating_add(1), place.took),
                Step::Anew => (Way::On, 0, 0),
            };
            if let Some(group) = self.sibling_groups.get_mut(&here.0) {
                if place.asked.0 == here.0 {
                    group.took = group.took.max(place.took);
                }
                if took == 0 {
                    took = group.took;
                }
            }
            // Two batches of two readers never push each other out.
            let most = SIBLING_PREFETCH_BYTES.min(max_bytes / 2);
            let bytes = (took * STEPS).max(FIRST_STEP).min(most);
            let mut batch = Batch {
                number: self.batches,
                ids: vec![file.root],
                distinct: BTreeSet::from([file.root]),
                room: bytes.saturating_sub(width(&file)),
                largest: bytes / LARGEST_PART,
            };
            (next.way, next.walked) = (Some(way), walked);
            self.bring(&here, way, &mut next, &mut batch, &mut is_cached);
            next.took = bytes - batch.room;
            next.brought = batch.ids.len();
            ids = batch.ids;
        }
        self.places.push_front(next);
        self.places.truncate(PLACES);
        Some(ids)
    }
    /// Fills `batch` for a read `here` that goes `way`: the files that way, the
    /// folder's others, and on a walk those of the folders after it.
    fn bring(
        &mut self,
        here: &Spot,
        way: Way,
        place: &mut Place,
        batch: &mut Batch,
        is_cached: &mut dyn FnMut(ObjectId) -> bool,
    ) {
        let other = match way {
            Way::On => Way::Back,
            Way::Back => Way::On,
        };
        let Some(group) = self.sibling_groups.get_mut(&here.0) else {
            return;
        };
        for way in [way, other] {
            let (passed, more) = group.beside(&here.1, way, batch, is_cached);
            if let Some(name) = passed {
                match way {
                    Way::On => place.high = (here.0, name),
                    Way::Back => place.low = (here.0, name),
                }
            }
            if !more {
                return;
            }
        }
        if way == Way::Back || place.walked < WALKED_FOLDERS {
            return;
        }
        let mut at = here.0;
        for _ in 0..BATCH_FOLDERS {
            let Some(next) = self.next_dir(at) else {
                return;
            };
            let Some(group) = self.sibling_groups.get_mut(&next) else {
                return;
            };
            let (passed, more) = group.beside(&[], Way::On, batch, is_cached);
            if let Some(name) = passed {
                place.high = (next, name);
            }
            if !more {
                return;
            }
            at = next;
        }
    }
    /// The place a read `here` goes on from, and how; or else the last place in
    /// its folder, which it ends.
    ///
    /// Every read that waits for the Store asks this, so it looks once for the
    /// files next to `here`, not once from each place.
    fn place_of(&self, here: &Spot) -> Option<(usize, Option<Step>)> {
        let (dir, name) = here;
        let group = self.sibling_groups.get(dir)?;
        if group.unread.contains(name) {
            let before = group.beyond(name, Way::Back);
            let after = group.beyond(name, Way::On);
            let passed = match before {
                None => self.passed_to(*dir, group),
                Some(_) => Vec::new(),
            };
            let ended = |spot: &Spot, way| {
                let group = self.sibling_groups.get(&spot.0);
                group.is_some_and(|group| group.beyond(&spot.1, way).is_none())
            };
            let places = self.places.iter().enumerate();
            let same_base = places.filter(|(_, place)| place.asked.0 .0 == dir.0);
            for (at, place) in same_base.clone() {
                let (high, low) = (&place.high, &place.low);
                let on = match high.0 == *dir {
                    true => high.1 < *name && before.is_none_or(|before| *before <= high.1),
                    false => {
                        passed.contains(&high.0 .1) && self.walks_on(place) && ended(high, Way::On)
                    }
                };
                if on && place.way != Some(Way::Back) {
                    return Some((at, Some(Step::Next(Way::On))));
                }
                let back =
                    low.0 == *dir && *name < low.1 && after.is_none_or(|after| low.1 <= *after);
                if back && place.way != Some(Way::On) {
                    return Some((at, Some(Step::Next(Way::Back))));
                }
            }
            for (at, place) in same_base.clone().filter(|(_, place)| place.took > 0) {
                if place.asked.0 == *dir {
                    continue;
                }
                if before.is_none() && place.way != Some(Way::Back) && ended(&place.high, Way::On) {
                    return Some((at, Some(Step::Next(Way::On))));
                }
                if after.is_none() && place.way != Some(Way::On) && ended(&place.low, Way::Back) {
                    return Some((at, Some(Step::Next(Way::Back))));
                }
            }
            // Whoever just read one folder to its end reads the next from its
            // start.
            let last = same_base.clone().next();
            let first = group.entries.first_key_value();
            if let Some((at, place)) =
                last.filter(|_| first.is_some_and(|(first, _)| first == name))
            {
                let group = self.sibling_groups.get(&place.asked.0);
                if place.asked.0 != *dir && group.is_some_and(SiblingGroup::read_to_end) {
                    return Some((at, Some(Step::Anew)));
                }
            }
        }
        let at = self.places.iter().position(|place| place.asked.0 == *dir)?;
        Some((at, None))
    }
    /// Whether the next folder's first file tells of a walk: a batch came here
    /// before, or the folder has more than the one file that was read alone. To
    /// read one file of each folder is no walk.
    fn walks_on(&self, place: &Place) -> bool {
        let group = self.sibling_groups.get(&place.asked.0);
        place.took > 0 || group.is_some_and(|group| group.entries.len() > 1)
    }
    /// The folders a walk comes through right before `dir`, back to the first
    /// that holds something unread, that one too.
    fn passed_to<'a>(&'a self, mut dir: Binding, mut group: &'a SiblingGroup) -> Vec<u64> {
        let mut passed = Vec::new();
        while passed.len() < PASSED_FOLDERS {
            let Some(before) = group.before else { break };
            let Some(found) = self.sibling_groups.get(&(dir.0, before)) else {
                break;
            };
            if found.next != Some(dir.1) {
                break;
            }
            passed.push(before);
            if !found.unread.is_empty() {
                break;
            }
            (dir, group) = ((dir.0, before), found);
        }
        passed
    }
    /// A read came to a file `batch` had brought.
    fn came(&mut self, batch: u32) {
        let place = self.places.iter_mut().find(|place| place.batch == batch);
        if let Some(place) = place.filter(|_| batch != 0) {
            place.read += 1;
        }
    }
    fn next_dir(&self, dir: Binding) -> Option<Binding> {
        let next = self.sibling_groups.get(&dir)?.next?;
        Some((dir.0, next))
    }
    /// A walk comes to `next` after `dir`.
    pub(crate) fn follows(&mut self, dir: Binding, next: u64) {
        if let Some(group) = self.sibling_groups.get_mut(&dir) {
            group.next = Some(next);
        }
        if let Some(group) = self.sibling_groups.get_mut(&(dir.0, next)) {
            group.before = Some(dir.1);
        }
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
