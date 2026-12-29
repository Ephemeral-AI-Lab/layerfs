//! One Commit's construction on a thread of the Store's construct pool, its
//! Save on the calling one.
//!
//! Each Store owns a small fixed pool of long-lived construct threads
//! ([`ConstructPool`], at most [`MAX_CONSTRUCT_THREADS`]): threads start
//! lazily as concurrent Commits need them, share one FIFO job queue, and join
//! when the Store drops, so sequential work keeps one thread, concurrent
//! Workspaces construct in parallel without head-of-line blocking, and thread
//! count never grows with Commits. A Commit's producer runs there as one job
//! and sends its finalized objects, in emission order, through a bounded queue
//! to the calling thread, which owns the Save (`!Send`) and accepts them while
//! the producer builds the next ones. A same-Save read is a request on the
//! same queue: the producer first hands over its pending batch, then waits for
//! the answer, so the Save has accepted every object emitted before the read,
//! exactly as when one thread did both. The queue holds at most one wave of the
//! backend ([`QUEUE_SLOTS_SQLITE`] or [`QUEUE_SLOTS_PG`] messages), and a batch
//! at most [`BATCH_BYTES`] or one larger object alone, the bounds Project Init
//! uses; nothing grows with the Commit.
//!
//! The first failure ends the pipeline, with no retry or replay. A refused
//! object stops the calling thread's acceptance and closes the queue, so the
//! producer's next hand-over is refused and construction ends; what it built
//! after the refused object is dropped. A failed construction ends the
//! producer, and the calling thread abandons the Save as before. A job that
//! panics ends its own Commit alone: the calling thread takes the panic up
//! again, and the construct thread is free for the next Commit.
use crate::store::CommitHandoff;
use layerfs_content::{
    AuthenticatedObjects, ContentError, ContentResult, FinalizedConsumer, FinalizedObject, ObjectId,
};
use layerfs_storage::{read::CapturedLocators, Save};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    sync::{mpsc, Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

/// Most canonical bytes in one batch; a larger object travels alone.
const BATCH_BYTES: usize = 256 * 1024;
/// Most objects in one batch.
const BATCH_OBJECTS: usize = 512;
/// Messages in flight to the Save on SQLite: 8 x 256 KiB = 2 MiB of objects
/// at the default small-file threshold (half a SQLite wave). The producer and
/// the Save each ride out the other's pauses instead of taking turns waiting:
/// #342 measured each waiting ~1.1 s of a 5.7 s Commit on PostgreSQL with half
/// a wave. A Save whose producer is faster than the Save thread fills the
/// hand-over queue; with 128 slots (32 MiB) a Commit of 5,000 random edits
/// gained about 16 MB of peak RSS (+28% on SQLite, +15% on PG) when the edit
/// plan made the producer fast (#439). 16 slots (4 MiB) still measured a
/// median peak +12.6% over main60 on that Commit; 8 slots bound the hand-over
/// at 2 MiB so the peak stays within the 10% line (measured in the campaign
/// report; the time cost is reported there too).
pub(super) const QUEUE_SLOTS_SQLITE: usize = 8;
/// Messages in flight to the Save on PostgreSQL: 32 x 256 KiB = 8 MiB of
/// objects at the default small-file threshold, half of a PostgreSQL
/// publication wave (`PUBLICATION_BYTES_MAX` 16 MiB). Measured on a Commit of
/// 5,000 random edits against main60: 8 MiB hand-over peaked +6.7% over main60
/// (90.4 against 84.7 MB) at 1321 ms; 16 MiB peaked +10.3-14.9% (92.8-93.5
/// against 80.8-84.8 MB) at 1113-1342 ms, no reliable time gain. 8 MiB keeps the
/// peak within the 10% line on both backends (#439).
pub(super) const QUEUE_SLOTS_PG: usize = 32;

/// How long a wait polls before it parks its thread.
const POLL: Duration = Duration::from_micros(200);

type Reply = ContentResult<Vec<Vec<u8>>>;
/// The job's result with the producer's walls: its sends, and its waits for
/// a read's answer.
type Done<T> = std::thread::Result<(T, Duration, Duration)>;

enum Message {
    /// Objects in emission order.
    Objects(Vec<FinalizedObject>),
    /// A same-Save read within a byte budget, answered once on its own
    /// channel.
    Read(Vec<ObjectId>, usize, mpsc::SyncSender<Reply>),
}

/// What the calling thread observed while the producer ran.
pub(super) struct Piped<T> {
    /// The producer's own result.
    pub(super) produced: T,
    /// The Save refused an object: the original error is the Save's, and
    /// the producer's result is not a complete construction.
    pub(super) rejected: bool,
    /// Time the calling thread spent accepting objects and serving reads.
    pub(super) accept: Duration,
    /// Both threads' hand-over walls, `accept` in nanoseconds among them.
    pub(super) handoff: CommitHandoff,
}

/// The producer's ends of the queue: the objects it has not handed over yet,
/// and the read provider that hands them over first.
struct Pipe {
    sender: mpsc::SyncSender<Message>,
    pending: RefCell<(Vec<FinalizedObject>, usize)>,
    /// Wall of its sends, and of its waits for a read's answer.
    blocked: Cell<Duration>,
    read_wait: Cell<Duration>,
}
impl Pipe {
    /// Hands the pending batch over; refused once the Save side stopped.
    fn flush(&self) -> ContentResult<()> {
        let objects = {
            let mut pending = self.pending.borrow_mut();
            if pending.0.is_empty() {
                return Ok(());
            }
            pending.1 = 0;
            std::mem::take(&mut pending.0)
        };
        self.send(Message::Objects(objects))
    }
    fn send(&self, message: Message) -> ContentResult<()> {
        let started = Instant::now();
        let sent = self
            .sender
            .send(message)
            .map_err(|_| ContentError::OutputRejected);
        self.blocked.set(self.blocked.get() + started.elapsed());
        sent
    }
    fn push(&self, object: FinalizedObject) -> ContentResult<()> {
        let bytes = object.canonical_len();
        if bytes > BATCH_BYTES {
            self.flush()?;
            return self.send(Message::Objects(vec![object]));
        }
        let full = {
            let pending = self.pending.borrow();
            !pending.0.is_empty()
                && (pending.0.len() == BATCH_OBJECTS || pending.1 + bytes > BATCH_BYTES)
        };
        if full {
            self.flush()?;
        }
        let mut pending = self.pending.borrow_mut();
        pending.0.push(object);
        pending.1 += bytes;
        Ok(())
    }
}
impl Pipe {
    /// Hands the pending batch over, then asks the Save side and waits.
    fn ask<T>(&self, message: impl FnOnce(mpsc::SyncSender<T>) -> Message) -> ContentResult<T> {
        self.flush()?;
        let (reply, answer) = mpsc::sync_channel(1);
        self.send(message(reply))?;
        let mut waited = Duration::ZERO;
        let answer = next(&answer, &mut waited);
        self.read_wait.set(self.read_wait.get() + waited);
        answer.ok_or(ContentError::OutputRejected)
    }
}
/// No length lookup crosses the pipe (#272): the pipe answers none, so a
/// read through it is served in today's waves. Construction reads a chunked
/// base through the base's `CanonicalClient`, which asks its own lengths;
/// the merge marker scan asks the Save on the calling thread.
impl AuthenticatedObjects for Pipe {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.ask(|reply| Message::Read(ids.to_vec(), usize::MAX, reply))?
    }
    fn read_canonical_batch_within(
        &self,
        ids: &[ObjectId],
        bytes: usize,
        _scope: layerfs_telemetry::timer::TimingScope<'_>,
    ) -> ContentResult<Vec<Vec<u8>>> {
        self.ask(|reply| Message::Read(ids.to_vec(), bytes, reply))?
    }
}
/// The producer's consumer: each object joins the pending batch.
struct PipeSink<'p>(&'p Pipe);
impl FinalizedConsumer for PipeSink<'_> {
    fn accept(&mut self, object: FinalizedObject) -> ContentResult<()> {
        self.0.push(object)
    }
}

/// The next message, or None once its sender is gone. A hand-over or a
/// read's answer usually follows within microseconds, while waking a parked
/// thread costs much more: a small Commit makes a dozen such exchanges, so
/// each wait first polls for [`POLL`] before it parks. Its whole wall is
/// added to `wait`.
fn next<T>(receiver: &mpsc::Receiver<T>, wait: &mut Duration) -> Option<T> {
    let started = Instant::now();
    let message = loop {
        match receiver.try_recv() {
            Ok(message) => break Some(message),
            Err(mpsc::TryRecvError::Disconnected) => break None,
            Err(mpsc::TryRecvError::Empty) if started.elapsed() < POLL => {
                std::thread::yield_now();
            }
            Err(mpsc::TryRecvError::Empty) => break receiver.recv().ok(),
        }
    };
    *wait += started.elapsed();
    message
}
fn nanos(time: Duration) -> u64 {
    time.as_nanos().min(u64::MAX as u128) as u64
}

/// Fixed ceiling on long-lived construct threads owned by one Store.
/// Threads start lazily as concurrent Commits need them so sequential work
/// keeps one thread while concurrent Workspaces overlap without head-of-line
/// blocking or unbounded arena growth.
const MAX_CONSTRUCT_THREADS: usize = 4;

/// One Commit's construction on a construct thread, with everything its
/// two closures captured.
type Job = Box<dyn FnOnce() + Send + 'static>;

#[derive(Default)]
struct PoolState {
    queue: VecDeque<Job>,
    busy: usize,
    workers: Vec<std::thread::JoinHandle<()>>,
    closed: bool,
}

#[derive(Default)]
struct SharedPool {
    /// Held only to enqueue, pop, spawn lazily, or mark teardown: never while
    /// a job runs, waits on its Save pipe, or is joined.
    state: Mutex<PoolState>,
    wake: Condvar,
}

/// Runs jobs from the shared FIFO queue until the Store closes the pool and
/// the queue is empty.
fn worker_loop(shared: Arc<SharedPool>) {
    let mut state = shared
        .state
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    loop {
        if let Some(job) = state.queue.pop_front() {
            state.busy += 1;
            drop(state);
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
            state = shared
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            state.busy -= 1;
            continue;
        }
        if state.closed {
            return;
        }
        state = shared
            .wake
            .wait(state)
            .unwrap_or_else(|poison| poison.into_inner());
    }
}

/// The Store's small fixed pool of long-lived construct threads (at most
/// [`MAX_CONSTRUCT_THREADS`]). Threads start lazily on demand and join when
/// the Store drops.
#[derive(Default)]
pub(crate) struct ConstructPool {
    pool: Arc<SharedPool>,
}

impl ConstructPool {
    /// Queues one job, starting a new worker thread when every existing worker
    /// is busy or spoken for by an earlier queued job, up to
    /// [`MAX_CONSTRUCT_THREADS`]. A failed spawn returns its error without
    /// queueing the job.
    fn submit(&self, job: Job) -> std::io::Result<()> {
        let mut state = self
            .pool
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if state.closed {
            return Err(worker_exited());
        }
        if state
            .busy
            .saturating_add(state.queue.len())
            .saturating_add(1)
            > state.workers.len()
            && state.workers.len() < MAX_CONSTRUCT_THREADS
        {
            let shared = Arc::clone(&self.pool);
            let thread = std::thread::Builder::new()
                .name("layerfs-commit-construct".into())
                .spawn(move || worker_loop(shared))?;
            state.workers.push(thread);
        }
        state.queue.push_back(job);
        self.pool.wake.notify_one();
        Ok(())
    }

    /// Runs `produce` as one job of the construct pool, over a read provider
    /// and a consumer that feed `save` and `consumer` on this thread. Returns
    /// once the job has ended and dropped all it owned but its result, which
    /// comes back here; a panic of the job resumes here.
    /// `handoff` decides whether the producer's unsent final batch can go to Save.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn construct<T: Send + 'static>(
        &self,
        save: &Save<'_>,
        consumer: &mut dyn FinalizedConsumer,
        locators: Option<&Arc<CapturedLocators>>,
        queue_slots: usize,
        produce: impl FnOnce(&dyn AuthenticatedObjects, &mut dyn FinalizedConsumer) -> T
            + Send
            + 'static,
        handoff: impl FnOnce(&T) -> bool + Send + 'static,
    ) -> std::io::Result<Piped<T>> {
        let (sender, receiver) = mpsc::sync_channel::<Message>(queue_slots);
        let (done, finished) = mpsc::sync_channel::<Done<T>>(1);
        self.submit(Box::new(move || {
            // Guard both the job and any undelivered result drop so a
            // panic ends only this Commit, never the pool's construct thread.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                    let pipe = Pipe {
                        sender,
                        pending: RefCell::new((Vec::new(), 0)),
                        blocked: Cell::new(Duration::ZERO),
                        read_wait: Cell::new(Duration::ZERO),
                    };
                    let produced = produce(&pipe, &mut PipeSink(&pipe));
                    if handoff(&produced) {
                        // The Save side reports a refusal to take the batch.
                        let _ = pipe.flush();
                    }
                    let blocked = pipe.blocked.get();
                    let read_wait = pipe.read_wait.get();
                    // First, so that no message follows the answer.
                    drop(pipe);
                    (produced, blocked, read_wait)
                }));
                let _ = done.send(outcome);
            }));
        }))?;
        let guard = JobGuard {
            receiver: Some(receiver),
            finished: Some(finished),
        };
        let mut rejected = false;
        let mut accept = Duration::ZERO;
        let mut wait = Duration::ZERO;
        // Ends when the job drops its sender, or at the first refusal.
        while let Some(message) = next(guard.receiver(), &mut wait) {
            let started = Instant::now();
            match message {
                Message::Objects(objects) => {
                    for object in objects {
                        if consumer.accept(object).is_err() {
                            rejected = true;
                            break;
                        }
                    }
                }
                // The Save keeps a failed read's original error, as before.
                Message::Read(ids, budget, reply) => {
                    let _ = reply.send(save.read_captured_canonical_batch(&ids, locators, budget));
                }
            }
            accept += started.elapsed();
            if rejected {
                break;
            }
        }
        // A stopped Save side refuses every later hand-over and read.
        match guard.finish(&mut wait) {
            Some(Ok((produced, blocked, read_wait))) => Ok(Piped {
                produced,
                rejected,
                accept,
                handoff: CommitHandoff {
                    accept_ns: nanos(accept),
                    wait_ns: nanos(wait),
                    blocked_ns: nanos(blocked),
                    read_wait_ns: nanos(read_wait),
                },
            }),
            Some(Err(panic)) => std::panic::resume_unwind(panic),
            None => Err(worker_exited()),
        }
    }
}

/// Closes the Save end and waits for the queued job even if the Commit thread
/// unwinds mid-accept, keeping the queued job from outliving the Commit or
/// dropping the final `Arc<Store>` on itself.
struct JobGuard<T> {
    receiver: Option<mpsc::Receiver<Message>>,
    finished: Option<mpsc::Receiver<Done<T>>>,
}
impl<T> JobGuard<T> {
    fn receiver(&self) -> &mpsc::Receiver<Message> {
        self.receiver.as_ref().expect("active pipeline receiver")
    }
    fn finish(mut self, wait: &mut Duration) -> Option<Done<T>> {
        drop(self.receiver.take());
        let finished = self.finished.take()?;
        next(&finished, wait)
    }
}
impl<T> Drop for JobGuard<T> {
    fn drop(&mut self) {
        drop(self.receiver.take());
        if let Some(finished) = self.finished.take() {
            let _ = finished.recv();
        }
    }
}

impl Drop for ConstructPool {
    /// Marks the pool closed and wakes every idle thread before joining, so no
    /// construct thread outlives the Store.
    fn drop(&mut self) {
        let workers = {
            let mut state = self
                .pool
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            state.closed = true;
            self.pool.wake.notify_all();
            std::mem::take(&mut state.workers)
        };
        let current = std::thread::current().id();
        for thread in workers {
            if thread.thread().id() != current {
                let _ = thread.join();
            }
        }
    }
}

/// The construct thread is gone, which cannot happen while its Store lives.
fn worker_exited() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::BrokenPipe,
        "commit construction worker exited",
    )
}
