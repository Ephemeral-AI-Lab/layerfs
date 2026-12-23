//! FULL records of one membership slice's new objects, encoded on worker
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
use super::super::state::{Kept, State, IDLE_ENCODE};
use crate::{
    encoding::{codec::CompressionWorkspace, encode_full, EncodedRecord},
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

/// The fewest canonical bytes of new objects for which a slice is offered to
/// the workers. Each worker readies an encode region before it claims an
/// object, about 25 ms of CPU over eight workers for a small file write.
/// Measured with and without the workers (#1440), below this they save no time
/// for one file, and about 5 ms for a Commit of 100 small files; from 1 MiB of
/// text they save more, growing with the size. The bound is per slice: a slice
/// of a wave's 512 objects, each under 1 KiB, stays under it however large the
/// Commit, and a Commit of 10,000 such files took as long either way.
const MIN_BYTES: usize = 512 * 1024;

/// The process's encode workers, started at the first slice offered to them.
static POOL: OnceLock<Pool> = OnceLock::new();

/// No one has claimed the object.
const TODO: u8 = 0;
/// A worker is encoding it.
const ENCODING: u8 = 1;
/// A worker's record (or its error) is ready.
const DONE: u8 = 2;
/// Admission took the record, or claimed the object to encode it itself.
const TAKEN: u8 = 3;

type Encoded = StorageResult<(EncodedRecord, SaveProfile)>;

struct Slot {
    state: AtomicU8,
    record: Mutex<Option<Encoded>>,
}

/// One slice's objects, shared by the workers and the Save thread.
pub(crate) struct Shared {
    /// The wave's objects; the slice's are `todo`, indexes into them.
    objects: Arc<[FinalizedObject]>,
    todo: Vec<usize>,
    capacities: StorageCapacities,
    index: HashMap<ObjectId, usize>,
    slots: Vec<Slot>,
    /// The next slot a worker tries to claim.
    next: AtomicUsize,
    /// Set when admission leaves the slice: workers claim nothing more.
    stop: AtomicBool,
    /// Guards the move to DONE, so a waiting Save thread misses no wakeup.
    ready: Mutex<()>,
    done: Condvar,
    /// Records encoded by workers and by the Save thread itself.
    by_workers: AtomicUsize,
    by_save: AtomicUsize,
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
                    state: AtomicU8::new(TODO),
                    record: Mutex::new(None),
                })
                .collect(),
            objects,
            todo,
            capacities,
            next: AtomicUsize::new(0),
            stop: AtomicBool::new(false),
            ready: Mutex::new(()),
            done: Condvar::new(),
            by_workers: AtomicUsize::new(0),
            by_save: AtomicUsize::new(0),
        }
    }

    /// No worker can claim anything more: admission left the slice, or
    /// every object is claimed.
    fn drained(&self) -> bool {
        self.stop.load(Ordering::Acquire) || self.next.load(Ordering::Relaxed) >= self.slots.len()
    }

    /// The record for `id`: the worker's, once it is done, or `Inline` when
    /// no worker had claimed it (admission now owns it).
    fn take(&self, id: ObjectId) -> Taken {
        let Some(&at) = self.index.get(&id) else {
            return Taken::Absent;
        };
        let slot = &self.slots[at];
        match slot
            .state
            .compare_exchange(TODO, TAKEN, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => {
                self.by_save.fetch_add(1, Ordering::Relaxed);
                return Taken::Inline;
            }
            // Taken once already (selection asks once per admitted object).
            Err(TAKEN) => return Taken::Absent,
            Err(_) => {}
        }
        let mut guard = lock(&self.ready);
        while slot.state.load(Ordering::Acquire) != DONE {
            guard = self
                .done
                .wait(guard)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        drop(guard);
        slot.state.store(TAKEN, Ordering::Release);
        match lock(&slot.record).take() {
            Some(encoded) => Taken::Record(encoded),
            None => Taken::Record(Err(StorageError::Integrity("encode worker"))),
        }
    }

    /// One worker on this slice: claims the next unclaimed object until the
    /// slice ends or admission leaves it. An encode that panics is that
    /// object's error.
    fn work(&self) {
        if self.drained() {
            return;
        }
        let Ok(mut encode) = Kept::<CompressionWorkspace>::new(&IDLE_ENCODE) else {
            // No region: the slice stops, so no worker comes back to it for
            // one, and admission encodes what no worker has claimed.
            self.stop.store(true, Ordering::Release);
            return;
        };
        while !self.stop.load(Ordering::Acquire) {
            let at = self.next.fetch_add(1, Ordering::Relaxed);
            let Some(&object) = self.todo.get(at) else {
                return;
            };
            let object = &self.objects[object];
            let slot = &self.slots[at];
            if slot
                .state
                .compare_exchange(TODO, ENCODING, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                continue;
            }
            let mut profile = SaveProfile::default();
            let started = Instant::now();
            let encoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                encode_full(
                    object.canonical(),
                    object.role(),
                    &self.capacities,
                    &mut encode,
                    &mut profile,
                )
            }));
            // A panic may leave the workspace half used: this worker stops,
            // and the region's next user builds a new one in it.
            let panicked = encoded.is_err();
            let encoded = encoded.unwrap_or(Err(StorageError::Integrity("encode worker")));
            *lock(&slot.record) = Some(encoded.map(|record| {
                SaveProfile::charge(&mut profile.full_ns, started);
                (record, profile)
            }));
            self.by_workers.fetch_add(1, Ordering::Relaxed);
            {
                let _guard = lock(&self.ready);
                slot.state.store(DONE, Ordering::Release);
            }
            self.done.notify_all();
            if panicked {
                return;
            }
        }
    }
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

    /// Takes `shared` off the queue, if no worker has drained it yet.
    fn withdraw(&self, shared: &Arc<Shared>) {
        lock(&self.jobs.queue)
            .slices
            .retain(|queued| !Arc::ptr_eq(queued, shared));
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        lock(&self.jobs.queue).closed = true;
        self.jobs.offered.notify_all();
    }
}

impl Jobs {
    /// One worker: joins the oldest slice with objects left to claim, and
    /// waits when there is none.
    fn serve(&self) {
        loop {
            let shared = {
                let mut queue = lock(&self.queue);
                loop {
                    if queue.closed {
                        return;
                    }
                    while queue.slices.front().is_some_and(|shared| shared.drained()) {
                        queue.slices.pop_front();
                    }
                    match queue.slices.front() {
                        Some(shared) => break Arc::clone(shared),
                        None => {
                            queue = self
                                .offered
                                .wait(queue)
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                        }
                    }
                }
            };
            shared.work();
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
    let shared = Arc::new(Shared::new(Arc::clone(objects), todo, capacities));
    pool.offer(&shared);
    let _stop = Stop {
        pool,
        shared: &shared,
    };
    admit(Some(&shared))
}

impl State<'_> {
    /// The objects of `objects[slice]` that admission may select FULL: new
    /// to the Store and to this Save, first in the slice, and not a pooled
    /// leaf. Indexes into `objects`.
    fn ahead_todo(&self, objects: &[FinalizedObject], slice: Range<usize>) -> Vec<usize> {
        let fetch = &self.storage.source;
        let mut seen = BTreeSet::new();
        slice
            .filter(|&at| objects[at].role() != ObjectRole::InodeLeaf)
            .filter(|&at| seen.insert(objects[at].id()))
            .filter(|&at| !self.packer.holds(objects[at].id()))
            .filter(|&at| self.deferred.canonical(objects[at].id()).is_none())
            .filter(|&at| fetch.located(std::iter::once(objects[at].id())).is_empty())
            .collect()
    }

    /// Runs `admit` over the slice `objects[slice]` while workers encode its
    /// FULL records ahead (`take_ahead`), when it has at least two of them
    /// and [`MIN_BYTES`].
    pub(crate) fn with_encode_ahead(
        &mut self,
        objects: &Arc<[FinalizedObject]>,
        slice: Range<usize>,
        admit: impl FnOnce(&mut Self) -> StorageResult<()>,
    ) -> StorageResult<()> {
        let todo = self.ahead_todo(objects, slice);
        let bytes: usize = todo.iter().map(|&at| objects[at].canonical().len()).sum();
        let pool = (todo.len() >= 2 && bytes >= MIN_BYTES).then(Pool::process);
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
