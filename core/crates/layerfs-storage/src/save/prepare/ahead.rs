//! FULL records of one membership slice's new payloads, encoded on worker
//! threads while the Save thread admits the slice (#342).
//!
//! Selection prepares the FULL record of every object it admits, so encoding
//! them on workers does no extra work: admission takes each record in the
//! order it always did (`SelectInput::full`), and the stored bytes are the
//! same, from the same `encode_full`. Only the codec runs on the workers;
//! every decision stays on the Save's thread.
//!
//! Each record is encoded once. Workers claim objects in slice order, one at
//! a time. When admission reaches an object, it takes the worker's record if
//! it is done, waits for it if a worker is encoding it, and otherwise claims
//! the object and encodes it itself, as a Save without workers does. So the
//! Save thread never waits for a whole slice, never waits on an object no
//! worker has started, and no record is encoded twice. Once admission leaves
//! the slice, workers claim nothing more: a record admission did not need is
//! not encoded at all.
//!
//! A slice with few new bytes is admitted without workers ([`MIN_BYTES`]):
//! waking them costs more CPU than encoding its records on the Save's thread,
//! for little or no time (#1440).
//!
//! The workers live as long as the process ([`Pool`]): a slice is a job they
//! take from a queue, not threads of its own. A 1.8 GB Commit admits about
//! 180 slices, and starting eight threads for each cost more CPU than the
//! threads saved (#342). The Saves of a process share the workers: a slice
//! offered while they encode another Save's is admitted as a Save without
//! workers admits it, and the workers join it when they are free. A slice
//! owns what it encodes (the wave's objects, shared), so admission leaves it
//! without waiting for a worker still encoding one of its objects.
//!
//! The workers also run the chunk delta trials the Save thread prepares just
//! ahead of admission (`trials.rs`, #433): they decode the base and encode the
//! chunk against it, before later FULL records. A trial and its result go
//! through the chunk's own slot, as its FULL record does, and two counters say
//! where to look: `offered`, written by the Save thread alone once the slot
//! holds a trial, and `tried`, moved on by the workers. A slot takes one trial
//! in its life, so no late result meets a newer one: one that was dropped
//! while a worker had it is thrown away by that worker.
//!
//! A worker that found nothing more to do keeps its regions while any slice is
//! open, as the next trial of it may be a moment away, and gives them back
//! when none is.
use super::{
    super::state::{Kept, State, IDLE_ENCODE},
    trials::{Trial, Tried},
};
use crate::{
    encoding::{
        codec::{CompressionWorkspace, DecompressionWorkspace},
        encode_full, EncodedRecord,
    },
    error::{StorageError, StorageResult},
    policy::StorageCapacities,
    save::SaveProfile,
};
use layerfs_content::{FinalizedObject, ObjectId, ObjectRole};
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    ops::Range,
    sync::{
        atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
        Arc, Condvar, Mutex, MutexGuard, OnceLock,
    },
    time::Instant,
};

/// Encode workers of the process: the cores less two (a Save's producer and
/// its own thread), at most eight. Each holds an encode region while it
/// encodes a slice; the regions return to the idle pool between slices.
fn workers() -> usize {
    std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .saturating_sub(2)
        .clamp(1, 8)
}

/// The fewest canonical bytes of new payloads for which a slice is offered to
/// the workers. Each worker readies an encode region before it claims an
/// object, about 25 ms of CPU over eight workers for a small file write.
/// Measured with and without the workers (#1440), below this they save no time
/// for one file, and about 5 ms for a Commit of 100 small files; from 1 MiB of
/// text they save more, growing with the size. The bound is per slice: a slice
/// of a Commit's wave, 512 objects, each under 1 KiB, stays under it however
/// large the Commit, and a Commit of 10,000 such files took as long either way.
/// An import's wave may have 3,500 objects (`IMPORT_BATCH_OBJECTS`), so its
/// slices of small files pass the bound and go to the workers.
const MIN_BYTES: usize = 512 * 1024;

/// The process's encode workers, started at the first slice offered to them.
static POOL: OnceLock<Pool> = OnceLock::new();

/// No trial was offered (`Slot::trial` only).
const NONE: u8 = 4;
/// Admission dropped the trial while a worker had it: the worker throws the
/// result away (`Slot::trial` only).
const DROPPED: u8 = 5;
/// No one has claimed the object.
const TODO: u8 = 0;
/// A worker is encoding it.
const ENCODING: u8 = 1;
/// A worker's record (or its error) is ready.
const DONE: u8 = 2;
/// Admission took the record, or claimed the object to encode it itself.
const TAKEN: u8 = 3;

type Encoded = StorageResult<(EncodedRecord, SaveProfile)>;

/// Who has one piece of work: a worker or admission, whichever claims first.
struct Claim(AtomicU8);

impl Claim {
    /// Moves it from `from` to `to`; false when it stood elsewhere.
    fn moves(&self, from: u8, to: u8) -> bool {
        self.0
            .compare_exchange(from, to, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    fn is(&self, state: u8) -> bool {
        self.0.load(Ordering::Acquire) == state
    }
}

struct Slot {
    /// The FULL record: TODO, then ENCODING and DONE by a worker, or TAKEN.
    record: Claim,
    /// The delta trial. The Save thread alone moves it NONE -> TODO, once,
    /// and to TAKEN or DROPPED; a worker TODO -> ENCODING -> DONE.
    trial: Claim,
    held: Mutex<Handed>,
}

/// What the Save thread and the workers hand each other for one object.
#[derive(Default)]
struct Handed {
    record: Option<Encoded>,
    trial: Option<Arc<Trial>>,
    tried: Option<Tried>,
}

/// One slice's objects, shared by the workers and the Save thread.
pub(crate) struct Shared {
    /// The wave's objects; the slice's are `todo`, indexes into them.
    pub(super) objects: Arc<[FinalizedObject]>,
    todo: Vec<usize>,
    pub(super) capacities: StorageCapacities,
    index: HashMap<ObjectId, usize>,
    slots: Vec<Slot>,
    /// The next slot a worker tries to claim.
    next: AtomicUsize,
    /// The slots below it may hold a trial. The Save thread alone raises it,
    /// after the slot's trial is TODO.
    offered: AtomicUsize,
    /// The next slot a worker looks at for a trial. The workers alone raise it.
    tried: AtomicUsize,
    /// Set when admission leaves the slice: workers claim nothing more.
    stop: AtomicBool,
    /// Guards the move to DONE, so a waiting Save thread misses no wakeup.
    ready: Mutex<()>,
    done: Condvar,
    /// Records encoded by workers and by the Save thread itself.
    by_workers: AtomicUsize,
    by_save: AtomicUsize,
    /// The workers' queue, to wake one for a trial.
    jobs: Arc<Jobs>,
}

/// What admission finds for one object.
enum Taken {
    /// Not a slice object for workers: selection encodes it as before.
    Absent,
    /// Claimed by admission before any worker: selection encodes it.
    Inline,
    /// The worker's record.
    Record(Encoded),
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Shared {
    fn new(
        objects: Arc<[FinalizedObject]>,
        todo: Vec<usize>,
        capacities: StorageCapacities,
        jobs: Arc<Jobs>,
    ) -> Self {
        Self {
            index: todo
                .iter()
                .enumerate()
                .map(|(at, &object)| (objects[object].id(), at))
                .collect(),
            slots: todo
                .iter()
                .map(|_| Slot {
                    record: Claim(AtomicU8::new(TODO)),
                    trial: Claim(AtomicU8::new(NONE)),
                    held: Mutex::default(),
                })
                .collect(),
            objects,
            todo,
            capacities,
            next: AtomicUsize::new(0),
            offered: AtomicUsize::new(0),
            tried: AtomicUsize::new(0),
            stop: AtomicBool::new(false),
            ready: Mutex::new(()),
            done: Condvar::new(),
            by_workers: AtomicUsize::new(0),
            by_save: AtomicUsize::new(0),
            jobs,
        }
    }

    /// No worker can claim anything now: admission left the slice, or every
    /// object is claimed and no trial waits.
    fn drained(&self) -> bool {
        self.stop.load(Ordering::Acquire)
            || self.next.load(Ordering::Relaxed) >= self.slots.len()
                && self.tried.load(Ordering::SeqCst) >= self.offered.load(Ordering::SeqCst)
    }

    /// The slot of `objects[at]`, `id`, when it is one admission may select:
    /// the first of its id, new to the Store and to the Save.
    pub(super) fn slot(&self, at: usize, id: ObjectId) -> Option<usize> {
        let slot = self.index.get(&id).copied()?;
        (self.todo[slot] == at).then_some(slot)
    }

    /// The chunk of slot `at`, for its trial.
    pub(super) fn object(&self, at: usize) -> &FinalizedObject {
        &self.objects[self.todo[at]]
    }

    /// Offers slot `at`'s trial to the workers and wakes one if any sleeps.
    /// False when the slot had one before: a slot takes no second.
    pub(super) fn offer_trial(&self, at: usize, trial: Arc<Trial>) -> bool {
        let slot = &self.slots[at];
        if !slot.trial.is(NONE) {
            return false;
        }
        lock(&slot.held).trial = Some(trial);
        slot.trial.0.store(TODO, Ordering::Release);
        self.offered.fetch_max(at + 1, Ordering::SeqCst);
        // A worker counts itself asleep before it looks a last time: either
        // it sees the trial or this sees it. It holds the queue from that
        // look until it sleeps, so taking the queue misses none.
        if self.jobs.asleep.load(Ordering::SeqCst) > 0 {
            drop(lock(&self.jobs.queue));
            self.jobs.offered.notify_one();
        }
        true
    }

    /// Admission wants slot `at`'s trial no more: no worker starts it, and
    /// one that has it throws its result away.
    pub(super) fn drop_trial(&self, at: usize) {
        let slot = &self.slots[at];
        // In the order a trial goes through these states, so one that moves on
        // meanwhile is met at the next.
        if slot.trial.moves(TODO, TAKEN) {
            lock(&slot.held).trial = None;
        } else if !slot.trial.moves(ENCODING, DROPPED) && slot.trial.moves(DONE, TAKEN) {
            lock(&slot.held).tried = None;
        }
    }

    /// The result of slot `at`'s trial once the worker that has it is done;
    /// `None` when none has: admission runs it itself.
    pub(super) fn take_trial(&self, at: usize) -> Option<Tried> {
        let slot = &self.slots[at];
        if !self.claimed_by_worker(&slot.trial) {
            lock(&slot.held).trial = None;
            return None;
        }
        let tried = lock(&slot.held).tried.take();
        Some(tried.unwrap_or(Err(StorageError::Integrity("encode worker"))))
    }

    /// The next trial no one has claimed, claimed for a worker, unless the
    /// next FULL record is of that object or one before it: admission needs
    /// both in object order, an object's FULL record first.
    fn next_trial(&self) -> Option<(usize, Arc<Trial>)> {
        loop {
            let at = self.tried.load(Ordering::SeqCst);
            if at >= self.offered.load(Ordering::SeqCst) || self.next.load(Ordering::Relaxed) <= at
            {
                return None;
            }
            // Whoever claims it moves the counter on, and so does whoever
            // finds nothing to claim there: each pass ends a slot.
            let claimed = self.slots[at].trial.moves(TODO, ENCODING);
            self.tried.fetch_max(at + 1, Ordering::SeqCst);
            if claimed {
                let trial = lock(&self.slots[at].held).trial.take();
                return trial.map(|trial| (at, trial));
            }
        }
    }

    /// Admission's side of one piece of work: `false` when it claims it here,
    /// else `true` once the worker that has it is done.
    fn claimed_by_worker(&self, claim: &Claim) -> bool {
        if claim.moves(TODO, TAKEN) {
            return false;
        }
        let mut guard = lock(&self.ready);
        while !claim.is(DONE) {
            guard = self
                .done
                .wait(guard)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        drop(guard);
        claim.0.store(TAKEN, Ordering::Release);
        true
    }

    /// A worker's side: what it claimed is ready. False when admission
    /// dropped it meanwhile.
    fn finish(&self, claim: &Claim) -> bool {
        let wanted = {
            let _guard = lock(&self.ready);
            claim.moves(ENCODING, DONE)
        };
        if wanted {
            self.done.notify_all();
        }
        wanted
    }

    /// The record for `id`: the worker's, once it is done, or `Inline` when
    /// no worker had claimed it (admission now owns it).
    fn take(&self, id: ObjectId) -> Taken {
        let Some(&at) = self.index.get(&id) else {
            return Taken::Absent;
        };
        let slot = &self.slots[at];
        // Taken once already (selection asks once per admitted object).
        if slot.record.is(TAKEN) {
            return Taken::Absent;
        }
        if !self.claimed_by_worker(&slot.record) {
            self.by_save.fetch_add(1, Ordering::Relaxed);
            return Taken::Inline;
        }
        let encoded = lock(&slot.held).record.take();
        Taken::Record(encoded.unwrap_or(Err(StorageError::Integrity("encode worker"))))
    }

    /// One worker on this slice: claims the next unclaimed object until the
    /// slice ends or admission leaves it. An encode that panics is that
    /// object's error. `regions` are the worker's: the encode region from its
    /// first piece of work on, the decode region from its first trial.
    fn work(&self, regions: &mut Regions) {
        if self.drained() {
            return;
        }
        if regions.encode.is_none() {
            regions.encode = Kept::new(&IDLE_ENCODE).ok();
        }
        let Some(encode) = regions.encode.as_mut() else {
            // No region: the slice stops, so no worker comes back to it for
            // one, and admission encodes what no worker has claimed.
            self.stop.store(true, Ordering::Release);
            return;
        };
        while !self.stop.load(Ordering::Acquire) {
            if let Some((at, trial)) = self.next_trial() {
                if regions.decode.is_none() {
                    regions.decode = DecompressionWorkspace::decoder_only().ok();
                }
                let (tried, panicked) = trial.run(self, at, encode, regions.decode.as_mut());
                drop(trial);
                let slot = &self.slots[at];
                lock(&slot.held).tried = Some(tried);
                if !self.finish(&slot.trial) {
                    lock(&slot.held).tried = None;
                }
                if panicked {
                    *regions = Regions::default();
                    return;
                }
                continue;
            }
            let at = self.next.fetch_add(1, Ordering::Relaxed);
            let Some(&object) = self.todo.get(at) else {
                return;
            };
            let object = &self.objects[object];
            let slot = &self.slots[at];
            if !slot.record.moves(TODO, ENCODING) {
                continue;
            }
            let mut profile = SaveProfile::default();
            let started = Instant::now();
            let encoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                encode_full(
                    object.canonical(),
                    object.role(),
                    &self.capacities,
                    encode,
                    &mut profile,
                )
            }));
            // A panic may leave the workspace half used: this worker leaves
            // the slice, and the region's next user builds a new one in it.
            let panicked = encoded.is_err();
            let encoded = encoded.unwrap_or(Err(StorageError::Integrity("encode worker")));
            lock(&slot.held).record = Some(encoded.map(|record| {
                SaveProfile::charge(&mut profile.full_ns, started);
                (record, profile)
            }));
            self.by_workers.fetch_add(1, Ordering::Relaxed);
            self.finish(&slot.record);
            if panicked {
                *regions = Regions::default();
                return;
            }
        }
    }
}

/// One worker's regions: 16 MiB to encode, and what the decoder needs to
/// rebuild a trial's base.
#[derive(Default)]
struct Regions {
    encode: Option<Kept<CompressionWorkspace>>,
    decode: Option<DecompressionWorkspace>,
}

/// Encode workers and the slices offered to them, oldest first.
struct Pool {
    jobs: Arc<Jobs>,
    /// The workers that started.
    size: usize,
}

struct Jobs {
    queue: Mutex<Queue>,
    offered: Condvar,
    /// Workers asleep, or about to look a last time before they sleep.
    asleep: AtomicUsize,
}

#[derive(Default)]
struct Queue {
    slices: VecDeque<Arc<Shared>>,
    /// Set when the pool is dropped: idle workers end.
    closed: bool,
}

impl Pool {
    /// Starts `threads` workers; a worker that cannot start is not counted.
    fn start(threads: usize) -> Self {
        let jobs = Arc::new(Jobs {
            queue: Mutex::new(Queue::default()),
            offered: Condvar::new(),
            asleep: AtomicUsize::new(0),
        });
        let size = (0..threads)
            .filter(|_| {
                let jobs = Arc::clone(&jobs);
                std::thread::Builder::new()
                    .name("layerfs-encode".into())
                    .spawn(move || jobs.serve())
                    .is_ok()
            })
            .count();
        Self { jobs, size }
    }

    /// The process's pool.
    fn process() -> &'static Self {
        POOL.get_or_init(|| Self::start(workers()))
    }

    fn offer(&self, shared: &Arc<Shared>) {
        lock(&self.jobs.queue).slices.push_back(Arc::clone(shared));
        self.jobs.offered.notify_all();
    }

    /// Takes `shared` off the queue. After the last slice the workers asleep
    /// give their regions back.
    fn withdraw(&self, shared: &Arc<Shared>) {
        let last = {
            let slices = &mut lock(&self.jobs.queue).slices;
            slices.retain(|queued| !Arc::ptr_eq(queued, shared));
            slices.is_empty()
        };
        if last {
            self.jobs.offered.notify_all();
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        lock(&self.jobs.queue).closed = true;
        self.jobs.offered.notify_all();
    }
}

impl Jobs {
    /// One worker: joins the oldest slice with something left to claim, and
    /// waits when there is none, without its regions once no slice is open.
    fn serve(&self) {
        let mut regions = Regions::default();
        while let Some(shared) = self.next_slice(&mut regions) {
            shared.work(&mut regions);
        }
    }

    /// The oldest slice with something to claim, once there is one; `None`
    /// when the pool ended.
    fn next_slice(&self, regions: &mut Regions) -> Option<Arc<Shared>> {
        let mut queue = lock(&self.queue);
        loop {
            // Counted before the look, so that an offer after it wakes this
            // worker (`Shared::offer_trial`).
            self.asleep.fetch_add(1, Ordering::SeqCst);
            // A slice with nothing left stays: a trial may still come.
            let found = queue.slices.iter().find(|shared| !shared.drained());
            let found = found.map(Arc::clone);
            if found.is_some() || queue.closed {
                self.asleep.fetch_sub(1, Ordering::SeqCst);
                return found.filter(|_| !queue.closed);
            }
            if queue.slices.is_empty() && regions.encode.is_some() {
                self.asleep.fetch_sub(1, Ordering::SeqCst);
                drop(queue);
                *regions = Regions::default();
                queue = lock(&self.queue);
                continue;
            }
            queue = self
                .offered
                .wait(queue)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.asleep.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// Stops the slice's workers and withdraws it however admission leaves it.
struct Stop<'a> {
    pool: &'a Pool,
    shared: &'a Arc<Shared>,
}
impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.pool.withdraw(self.shared);
    }
}

/// Runs `admit` with the objects of `todo` (indexes into `objects`) offered
/// to `pool`'s workers. With no pool or fewer than two workers, nothing is
/// offered and `admit` sees no shared slice.
fn with_workers<R>(
    pool: Option<&Pool>,
    objects: &Arc<[FinalizedObject]>,
    todo: Vec<usize>,
    capacities: StorageCapacities,
    admit: impl FnOnce(Option<&Arc<Shared>>) -> R,
) -> R {
    let Some(pool) = pool.filter(|pool| pool.size >= 2) else {
        return admit(None);
    };
    let shared = Arc::new(Shared::new(
        Arc::clone(objects),
        todo,
        capacities,
        Arc::clone(&pool.jobs),
    ));
    pool.offer(&shared);
    let _stop = Stop {
        pool,
        shared: &shared,
    };
    admit(Some(&shared))
}

impl State<'_> {
    /// New payloads in slice order. Ordinary records only copy bytes,
    /// but chunk trials also need the slots of new file boundaries.
    fn ahead_todo(&self, objects: &[FinalizedObject], slice: Range<usize>) -> Vec<usize> {
        let fetch = &self.storage.source;
        let mut seen = BTreeSet::new();
        slice
            .filter(|&at| {
                matches!(
                    objects[at].role(),
                    ObjectRole::WholeFile | ObjectRole::Chunk | ObjectRole::FileState
                )
            })
            .filter(|&at| seen.insert(objects[at].id()))
            .filter(|&at| !self.packer.holds(objects[at].id()))
            .filter(|&at| self.deferred.canonical(objects[at].id()).is_none())
            .filter(|&at| fetch.located(std::iter::once(objects[at].id())).is_empty())
            .collect()
    }

    /// Runs `admit` over the slice `objects[slice]` while workers encode its
    /// payloads ahead (`take_ahead`), when it has at least two of them
    /// and [`MIN_BYTES`].
    pub(crate) fn with_encode_ahead(
        &mut self,
        objects: &Arc<[FinalizedObject]>,
        slice: Range<usize>,
        admit: impl FnOnce(&mut Self) -> StorageResult<()>,
    ) -> StorageResult<()> {
        let todo = self.ahead_todo(objects, slice);
        let (count, bytes) = todo
            .iter()
            .map(|&at| &objects[at])
            .filter(|o| o.role() != ObjectRole::FileState)
            .fold((0, 0), |(n, bytes), o| (n + 1, bytes + o.canonical().len()));
        let pool = (count >= 2 && bytes >= MIN_BYTES).then(Pool::process);
        let capacities = self.storage.capacities();
        let result = with_workers(pool, objects, todo, capacities, |shared| {
            self.ahead = shared.cloned();
            let admitted = admit(self);
            if let Some(shared) = shared {
                let index = &mut self.profile.index;
                index.ahead_by_workers += shared.by_workers.load(Ordering::Relaxed) as u64;
                index.ahead_by_save += shared.by_save.load(Ordering::Relaxed) as u64;
            }
            admitted
        });
        // However the slice ended, no trial of it is taken any more.
        self.trials = Default::default();
        self.ahead = None;
        result
    }

    /// The FULL record a worker encoded for `id`, counted as selection counts
    /// the records it prepares; None when selection is to encode it itself.
    /// The time admission waits for a worker is charged as FULL encoding.
    pub(crate) fn take_ahead(&mut self, id: ObjectId) -> StorageResult<Option<EncodedRecord>> {
        let Some(shared) = self.ahead.as_ref() else {
            return Ok(None);
        };
        let started = Instant::now();
        let taken = shared.take(id);
        let elapsed = started.elapsed().as_nanos() as u64;
        self.profile.full_ns = self.profile.full_ns.saturating_add(elapsed);
        match taken {
            Taken::Absent | Taken::Inline => Ok(None),
            Taken::Record(encoded) => {
                self.profile.off_thread.wait_ns =
                    self.profile.off_thread.wait_ns.saturating_add(elapsed);
                let (record, profile) = encoded?;
                self.profile.off_thread.encode_ns = self
                    .profile
                    .off_thread
                    .encode_ns
                    .saturating_add(profile.full_ns);
                self.profile.diag.probe_ns = self
                    .profile
                    .diag
                    .probe_ns
                    .saturating_add(profile.diag.probe_ns);
                if record.is_stored() {
                    self.profile.stored_records = self.profile.stored_records.saturating_add(1);
                }
                Ok(Some(record))
            }
        }
    }
}
