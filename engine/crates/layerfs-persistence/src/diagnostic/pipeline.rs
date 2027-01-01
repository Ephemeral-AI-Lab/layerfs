//! Bounded windows between the snapshot owner and the content checkers.
use super::{
    reader::{
        fetch_packs_shared, LocationRows, Locations, ObjectReads, PackRequest, PackResults, Packs,
        Reader, PACK_BYTES,
    },
    shared::{Budget, SharedContext, MAX_IN_FLIGHT_WINDOWS},
    view::View,
    Options,
};
use crate::backend::error::BackendError;
use layerfs_content::ObjectId;
use layerfs_storage::{
    location::{InodeValueRow, ObjectLocation, SignatureRow},
    port::PersistenceError,
    StoragePolicy,
};
use std::collections::VecDeque;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, SyncSender, TryRecvError},
    Arc, Condvar, Mutex,
};
use std::time::Duration;

#[derive(Default)]
pub(crate) struct Window {
    pub ids: Vec<ObjectId>,
    // Store windows already know which physical packs they must audit.
    pub packs: Vec<PackRequest>,
    pub bytes: usize,
    pub(super) locations: Option<Locations>,
}

impl Window {
    fn byte_cost(&self) -> usize {
        if self.bytes > 0 {
            return self.bytes;
        }
        if !self.packs.is_empty() {
            return self.packs.iter().map(|&(_, len)| len).sum();
        }
        if let Some(locations) = &self.locations {
            return locations.packs(&self.ids).values().sum();
        }
        0
    }
}

pub(crate) struct Prepared {
    locations: Locations,
    pub packs: Packs,
    pub audit_packs: bool,
}

impl Prepared {
    fn fetch(
        read: &dyn ObjectReads,
        window: Window,
        options: Options<'_>,
        shared: Option<&SharedContext>,
    ) -> Result<Self, BackendError> {
        let locations = window.locations.unwrap_or_else(|| {
            let mut locations = Locations::default();
            locations.fetch_shared(read, &window.ids, options, shared.map(|s| &s.locations));
            locations
        });
        options.check()?;
        let audit_packs = !window.packs.is_empty();
        let requests = if !audit_packs {
            let mut bytes = 0;
            locations
                .packs(&window.ids)
                .into_iter()
                .enumerate()
                .take_while(|&(index, (_, length))| {
                    bytes += length;
                    index == 0 || bytes <= PACK_BYTES
                })
                .map(|(_, request)| request)
                .collect()
        } else {
            window.packs
        };
        let packs = fetch_packs_shared(read, &requests, options, shared.map(|s| &s.packs));
        options.check()?;
        Ok(Self {
            locations,
            packs,
            audit_packs,
        })
    }

    pub(super) fn pack_id(&self, id: &ObjectId) -> Option<i64> {
        self.locations.pack_id(id)
    }

    pub fn install(self, reader: &Reader<'_>) {
        reader.stage(self.locations, self.packs);
    }
}

pub(crate) type IoFn = Box<dyn FnOnce(&dyn ObjectReads, Options<'_>) + Send>;
type FetchRunFn = Box<dyn FnOnce(&Reader<'_>, Prepared, Options<'_>) + Send>;
type CpuRunFn = Box<dyn FnOnce(&Reader<'_>, Options<'_>) + Send>;

pub(crate) struct FetchJob {
    window: Window,
    run: FetchRunFn,
    cancel: Box<dyn FnOnce(BackendError) + Send>,
}

pub(crate) struct CpuJob {
    run: CpuRunFn,
    cancel: Box<dyn FnOnce(BackendError) + Send>,
}

pub(crate) enum PgWork {
    Io(IoFn),
    Fetch(FetchJob),
    Done,
}

pub(crate) enum CpuWork {
    Job(CpuJob),
    Done,
}

struct QueueState {
    io: VecDeque<IoFn>,
    fetch: VecDeque<FetchJob>,
    cpu: VecDeque<CpuJob>,
    closed: bool,
    cpu_done: bool,
    active_cpu: usize,
    active_pg: usize,
}

/// Shared coordinator/fetcher/checker queue bounded by `Budget` (IN_FLIGHT_BYTES).
/// PostgreSQL readers always serve `io` follow-ups before pulling new `fetch`
/// windows, preventing deadlock even when all CPU workers await follow-up reads.
pub(crate) struct RemoteQueue {
    state: Mutex<QueueState>,
    cv_io: Condvar,
    cv_cpu: Condvar,
    pub(in crate::diagnostic) budget: Arc<Budget>,
    pub(crate) stopped: Arc<AtomicBool>,
    pub(crate) shared: Option<SharedContext>,
}

impl RemoteQueue {
    pub(crate) fn new(stopped: Arc<AtomicBool>, shared: Option<SharedContext>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(QueueState {
                io: VecDeque::new(),
                fetch: VecDeque::new(),
                cpu: VecDeque::new(),
                closed: false,
                cpu_done: false,
                active_cpu: 0,
                active_pg: 0,
            }),
            cv_io: Condvar::new(),
            cv_cpu: Condvar::new(),
            budget: Arc::new(Budget::new()),
            stopped,
            shared,
        })
    }

    pub(crate) fn register_pg(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.active_pg += 1;
        }
    }

    pub(crate) fn finish_pg(&self) {
        let close_all = if let Ok(mut guard) = self.state.lock() {
            guard.active_pg = guard.active_pg.saturating_sub(1);
            guard.active_pg == 0 && (guard.active_cpu > 0 || !guard.closed)
        } else {
            true
        };
        if close_all {
            self.close_pipeline(true);
        }
    }

    pub(crate) fn register_cpu(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.active_cpu += 1;
        }
    }

    pub(crate) fn finish_cpu(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.active_cpu = guard.active_cpu.saturating_sub(1);
            if guard.active_cpu == 0 {
                self.cv_io.notify_all();
            }
        }
    }

    pub(crate) fn next_pg_work(&self, options: Options<'_>) -> PgWork {
        let Ok(mut guard) = self.state.lock() else {
            return PgWork::Done;
        };
        loop {
            if self.stopped.load(Ordering::Relaxed) {
                return PgWork::Done;
            }
            if let Some(io) = guard.io.pop_front() {
                return PgWork::Io(io);
            }
            if options.check().is_err() {
                if guard.cpu_done || guard.active_cpu == 0 {
                    return PgWork::Done;
                }
                let Ok((next, _)) = self.cv_io.wait_timeout(guard, Duration::from_millis(10))
                else {
                    return PgWork::Done;
                };
                guard = next;
                continue;
            }
            if !guard.closed {
                if let Some(job) = guard.fetch.pop_front() {
                    return PgWork::Fetch(job);
                }
            } else if guard.cpu_done || guard.active_cpu == 0 {
                return PgWork::Done;
            }
            let Ok((next, _)) = self.cv_io.wait_timeout(guard, Duration::from_millis(10)) else {
                return PgWork::Done;
            };
            guard = next;
        }
    }

    pub(crate) fn push_cpu(&self, job: CpuJob) {
        if let Ok(mut guard) = self.state.lock() {
            if guard.closed || self.stopped.load(Ordering::Relaxed) {
                drop(guard);
                (job.cancel)(BackendError::Cancelled);
                return;
            }
            guard.cpu.push_back(job);
            self.cv_cpu.notify_one();
        } else {
            (job.cancel)(BackendError::Unknown);
        }
    }

    pub(crate) fn next_cpu_work(&self, options: Options<'_>) -> CpuWork {
        let Ok(mut guard) = self.state.lock() else {
            return CpuWork::Done;
        };
        loop {
            if options.check().is_err() || self.stopped.load(Ordering::Relaxed) {
                while let Some(job) = guard.cpu.pop_front() {
                    (job.cancel)(BackendError::Cancelled);
                }
                return CpuWork::Done;
            }
            if let Some(job) = guard.cpu.pop_front() {
                return CpuWork::Job(job);
            }
            if guard.closed {
                return CpuWork::Done;
            }
            let Ok((next, _)) = self.cv_cpu.wait_timeout(guard, Duration::from_millis(10)) else {
                return CpuWork::Done;
            };
            guard = next;
        }
    }

    pub(crate) fn send_io(&self, io: IoFn) -> Result<(), PersistenceError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        if self.stopped.load(Ordering::Relaxed) {
            return Err(PersistenceError::BackendUnavailable);
        }
        guard.io.push_back(io);
        self.cv_io.notify_one();
        Ok(())
    }

    pub(crate) fn close_pipeline(&self, abort: bool) {
        if abort {
            self.stopped.store(true, Ordering::Relaxed);
        }
        self.budget.close();
        let (pending_fetch, pending_cpu) = match self.state.lock() {
            Ok(mut guard) => {
                guard.closed = true;
                (
                    std::mem::take(&mut guard.fetch),
                    std::mem::take(&mut guard.cpu),
                )
            }
            Err(_) => return,
        };
        let reason = if abort {
            BackendError::Cancelled
        } else {
            BackendError::Closed
        };
        for job in pending_fetch {
            (job.cancel)(reason);
        }
        for job in pending_cpu {
            (job.cancel)(reason);
        }
        self.cv_io.notify_all();
        self.cv_cpu.notify_all();
    }

    pub(crate) fn mark_cpu_done(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.cpu_done = true;
            self.cv_io.notify_all();
        }
    }
}

pub(crate) fn pg_fetcher(
    queue: &RemoteQueue,
    read: &dyn ObjectReads,
    options: Options<'_>,
) -> Result<(), BackendError> {
    loop {
        match queue.next_pg_work(options) {
            PgWork::Io(io) => io(read, options),
            PgWork::Fetch(job) => {
                let prepared = Prepared::fetch(read, job.window, options, queue.shared.as_ref());
                match prepared {
                    Ok(prepared) => {
                        // Stop a reader whose connection died mid-audit instead of
                        // pulling further windows and turning them into Unknown noise.
                        let lost = prepared.packs.values().find_map(|res| match res {
                            Err(PersistenceError::Uncertain) => Some(BackendError::Unknown),
                            Err(PersistenceError::BackendUnavailable) => Some(BackendError::Closed),
                            _ => None,
                        });
                        if let Some(error) = lost {
                            (job.cancel)(error);
                            queue.close_pipeline(false);
                            return Err(error);
                        }
                        let run = job.run;
                        let cancel = job.cancel;
                        queue.push_cpu(CpuJob {
                            run: Box::new(move |reader, options| run(reader, prepared, options)),
                            cancel,
                        });
                    }
                    Err(error) => (job.cancel)(error),
                }
            }
            PgWork::Done => return Ok(()),
        }
    }
}

pub(crate) fn cpu_worker(
    queue: &RemoteQueue,
    policy: StoragePolicy,
    ceiling: i64,
    options: Options<'_>,
) -> Result<(), BackendError> {
    let read = RemoteReads { queue, options };
    let reader = Reader::with_shared(&read, policy, ceiling, options, queue.shared.clone())
        .map_err(|_| BackendError::Integrity)?;
    loop {
        match queue.next_cpu_work(options) {
            CpuWork::Job(job) => (job.run)(&reader, options),
            CpuWork::Done => return Ok(()),
        }
    }
}

enum Input {
    Acquired(Prepared),
}

pub(crate) type Job = Box<dyn FnOnce(&Reader<'_>, &dyn ObjectReads, Options<'_>) + Send>;

type Read = Box<dyn FnOnce(&dyn ObjectReads, Options<'_>) + Send>;

enum Event {
    Read(Read),
    Checked,
}

pub(crate) struct Ticket<T> {
    rx: Receiver<Result<T, BackendError>>,
    bytes: usize,
    budget: Option<Arc<Budget>>,
}

impl<T> Drop for Ticket<T> {
    fn drop(&mut self) {
        if let Some(budget) = self.budget.take() {
            budget.release(self.bytes);
        }
    }
}

pub(crate) struct Pipeline<'a> {
    options: Options<'a>,
    jobs: Vec<SyncSender<Job>>,
    index: usize,
    local: Option<(&'a dyn ObjectReads, Receiver<Event>)>,
    remote: Option<Arc<RemoteQueue>>,
    active: usize,
}

impl Drop for Pipeline<'_> {
    fn drop(&mut self) {
        if let Some(remote) = &self.remote {
            remote.close_pipeline(self.active > 0);
        }
    }
}

impl<'a> Pipeline<'a> {
    pub fn local<T>(
        view: &dyn View,
        policy: StoragePolicy,
        ceiling: i64,
        options: Options<'_>,
        run: impl FnOnce(&mut Pipeline<'_>) -> Result<T, BackendError>,
    ) -> Result<T, BackendError> {
        std::thread::scope(|scope| {
            let (jobs, queue) = mpsc::sync_channel(1);
            let (events, receive) = mpsc::channel();
            let worker = std::thread::Builder::new()
                .name("verify-check".into())
                .spawn_scoped(scope, move || {
                    let read = LocalReads { events, options };
                    worker(&read, policy, ceiling, options, queue, || {
                        let _ = read.events.send(Event::Checked);
                    })
                })
                .map_err(|_| BackendError::Capacity)?;
            let mut pipeline = Pipeline {
                options,
                jobs: vec![jobs],
                index: 0,
                local: Some((view.content(), receive)),
                remote: None,
                active: 0,
            };
            let result = run(&mut pipeline);
            // Drop both channels before joining, including any outstanding
            // reply senders queued by a checker after the last result read.
            drop(pipeline);
            let worker = worker.join().map_err(|_| BackendError::Unknown)?;
            result.and_then(|value| worker.map(|()| value))
        })
    }

    pub fn remote_pooled(options: Options<'a>, queue: Arc<RemoteQueue>) -> Self {
        Self {
            options,
            jobs: Vec::new(),
            index: 0,
            local: None,
            remote: Some(queue),
            active: 0,
        }
    }

    pub fn is_remote(&self) -> bool {
        self.remote.is_some()
    }

    pub fn width(&self) -> usize {
        if self.local.is_some() {
            2
        } else {
            MAX_IN_FLIGHT_WINDOWS
        }
    }

    pub fn can_fit(&self, window: &Window) -> bool {
        if let Some(remote) = &self.remote {
            remote.budget.can_fit(window.byte_cost())
        } else {
            self.active < self.width()
        }
    }

    pub fn submit<T: Send + 'static>(
        &mut self,
        window: Window,
        check: impl FnOnce(&Reader<'_>, Prepared, Options<'_>) -> Result<T, BackendError>
            + Send
            + 'static,
    ) -> Result<Ticket<T>, BackendError> {
        self.options.check()?;
        let (answer, rx) = mpsc::sync_channel(1);
        if let Some(remote) = &self.remote {
            let bytes = window.byte_cost();
            remote.budget.acquire(bytes, || self.options.check())?;
            let answer_cancel = answer.clone();
            let fetch = FetchJob {
                window,
                run: Box::new(move |reader, input, options| {
                    let result = options.check().and_then(|()| check(reader, input, options));
                    let _ = answer.send(result);
                }),
                cancel: Box::new(move |error| {
                    let _ = answer_cancel.send(Err(error));
                }),
            };
            let budget = Arc::clone(&remote.budget);
            let Ok(mut guard) = remote.state.lock() else {
                budget.release(bytes);
                return Err(BackendError::Unknown);
            };
            if guard.closed || remote.stopped.load(Ordering::Relaxed) {
                drop(guard);
                budget.release(bytes);
                return Err(BackendError::Closed);
            }
            guard.fetch.push_back(fetch);
            remote.cv_io.notify_one();
            drop(guard);
            self.active += 1;
            return Ok(Ticket {
                rx,
                bytes,
                budget: Some(budget),
            });
        }
        let (read, _) = self.local.as_ref().ok_or(BackendError::Closed)?;
        let input = Input::Acquired(Prepared::fetch(*read, window, self.options, None)?);
        let job: Job = Box::new(move |reader, _, options| {
            let Input::Acquired(prepared) = input;
            let result = options
                .check()
                .and_then(|()| check(reader, prepared, options));
            let _ = answer.send(result);
        });
        let lane = &self.jobs[self.index];
        lane.send(job).map_err(|_| BackendError::Closed)?;
        self.index = (self.index + 1) % self.jobs.len();
        self.active += 1;
        Ok(Ticket {
            rx,
            bytes: 0,
            budget: None,
        })
    }

    pub fn receive<T>(&mut self, ticket: Ticket<T>) -> Result<T, BackendError> {
        let Some((read, events)) = &self.local else {
            let result = loop {
                self.options.check()?;
                match ticket.rx.recv_timeout(POLL) {
                    Ok(result) => break result,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break Err(BackendError::Closed),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            };
            self.active = self.active.saturating_sub(1);
            drop(ticket);
            return result;
        };
        let result = loop {
            self.options.check()?;
            match ticket.rx.try_recv() {
                Ok(result) => break result,
                Err(TryRecvError::Disconnected) => break Err(BackendError::Closed),
                Err(TryRecvError::Empty) => {}
            }
            match events.recv_timeout(POLL) {
                Ok(Event::Read(request)) => request(*read, self.options),
                Ok(Event::Checked) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break Err(BackendError::Closed),
            }
        };
        self.active = self.active.saturating_sub(1);
        drop(ticket);
        result
    }
}

const POLL: Duration = Duration::from_millis(10);

pub(crate) fn worker(
    read: &dyn ObjectReads,
    policy: StoragePolicy,
    ceiling: i64,
    options: Options<'_>,
    jobs: Receiver<Job>,
    checked: impl Fn(),
) -> Result<(), BackendError> {
    let reader =
        Reader::with_policy(read, policy, ceiling, options).map_err(|_| BackendError::Integrity)?;
    for job in jobs {
        options.check()?;
        job(&reader, read, options);
        checked();
    }
    Ok(())
}

struct RemoteReads<'a> {
    queue: &'a RemoteQueue,
    options: Options<'a>,
}

impl RemoteReads<'_> {
    fn ask<T: Send + 'static>(
        &self,
        read: impl FnOnce(&dyn ObjectReads, Options<'_>) -> Result<T, PersistenceError> + Send + 'static,
    ) -> Result<T, PersistenceError> {
        self.options.check()?;
        let (reply, answer) = mpsc::sync_channel(1);
        self.queue.send_io(Box::new(move |view, options| {
            let _ = reply.send(read(view, options));
        }))?;
        loop {
            self.options.check()?;
            if self.queue.stopped.load(Ordering::Relaxed) {
                return Err(PersistenceError::BackendUnavailable);
            }
            match answer.recv_timeout(POLL) {
                Ok(result) => return result,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(PersistenceError::BackendUnavailable)
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

impl ObjectReads for RemoteReads<'_> {
    fn locate_rows(&self, ids: &[ObjectId]) -> LocationRows {
        let ids = ids.to_vec();
        self.ask(move |read, _| read.locate_rows(&ids))
    }
    fn location(&self, id: &ObjectId) -> Result<Option<ObjectLocation>, PersistenceError> {
        let id = *id;
        self.ask(move |read, _| read.location(&id))
    }
    fn packs(&self, requests: &[PackRequest], _: Options<'_>) -> PackResults {
        let count = requests.len();
        let requests = requests.to_vec();
        self.ask(move |read, options| Ok(read.packs(&requests, options)))
            .unwrap_or_else(|e| vec![Err(e); count])
    }
    fn inode_values(&self, ids: &[u32]) -> Result<Vec<InodeValueRow>, PersistenceError> {
        let ids = ids.to_vec();
        self.ask(move |read, _| read.inode_values(&ids))
    }
    fn inode_values_bulk(&self, ids: &[u32]) -> Result<Vec<InodeValueRow>, PersistenceError> {
        let ids = ids.to_vec();
        self.ask(move |read, _| read.inode_values_bulk(&ids))
    }
    fn signatures(&self) -> Result<Vec<SignatureRow>, PersistenceError> {
        self.ask(|read, _| read.signatures())
    }
}

struct LocalReads<'a> {
    events: mpsc::Sender<Event>,
    options: Options<'a>,
}

impl LocalReads<'_> {
    fn ask<T: Send + 'static>(
        &self,
        read: impl FnOnce(&dyn ObjectReads, Options<'_>) -> Result<T, PersistenceError> + Send + 'static,
    ) -> Result<T, PersistenceError> {
        self.options.check()?;
        let (reply, answer) = mpsc::sync_channel(1);
        self.events
            .send(Event::Read(Box::new(move |view, options| {
                let _ = reply.send(read(view, options));
            })))
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        answer
            .recv()
            .map_err(|_| PersistenceError::BackendUnavailable)?
    }
}

impl ObjectReads for LocalReads<'_> {
    fn locate_rows(&self, ids: &[ObjectId]) -> LocationRows {
        let ids = ids.to_vec();
        self.ask(move |read, _| read.locate_rows(&ids))
    }
    fn location(&self, id: &ObjectId) -> Result<Option<ObjectLocation>, PersistenceError> {
        let id = *id;
        self.ask(move |read, _| read.location(&id))
    }
    fn packs(&self, requests: &[PackRequest], _: Options<'_>) -> PackResults {
        let count = requests.len();
        let requests = requests.to_vec();
        self.ask(move |read, options| Ok(read.packs(&requests, options)))
            .unwrap_or_else(|e| vec![Err(e); count])
    }
    fn inode_values(&self, ids: &[u32]) -> Result<Vec<InodeValueRow>, PersistenceError> {
        let ids = ids.to_vec();
        self.ask(move |read, _| read.inode_values(&ids))
    }
    fn signatures(&self) -> Result<Vec<SignatureRow>, PersistenceError> {
        self.ask(|read, _| read.signatures())
    }
}
