//! Bounded windows between the snapshot coordinator and connection-owning peers.
use super::reader::{
    fetch_packs_shared, LocationRows, ObjectReads, PackRequest, PackResults, Packs, Reader,
    PACK_BYTES,
};
use super::shared::{CachedPack, SharedContext};
use super::{scratch::Scratch, view::View, Options};
use crate::backend::error::BackendError;
use layerfs_content::ObjectId;
use layerfs_storage::location::{InodeValueRow, ObjectLocation, SignatureRow};
use layerfs_storage::{port::PersistenceError, StoragePolicy};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::Duration;
const MAX_PENDING: usize = 6;
const POLL: Duration = Duration::from_millis(5);
type PinnedPack = Option<(i64, Result<CachedPack, PersistenceError>)>;

#[derive(Default)]
pub(crate) struct Window {
    pub packs: Vec<PackRequest>,
    pub bytes: usize,
    pub pinned_pack: Option<i64>,
    pub keep_pinned: bool,
    prepared: Option<Packs>,
}

/// Shared stop and originating-error signal across coordinator and PG peers.
pub(crate) struct FatalState {
    failed: AtomicBool,
    pub(crate) stopped: Arc<AtomicBool>,
    first_error: Mutex<Option<BackendError>>,
    interrupts: Mutex<Vec<rusqlite::InterruptHandle>>,
}

impl FatalState {
    pub(crate) fn new(stopped: Arc<AtomicBool>) -> Arc<Self> {
        Arc::new(Self {
            failed: AtomicBool::new(false),
            stopped,
            first_error: Mutex::new(None),
            interrupts: Mutex::new(Vec::new()),
        })
    }
    pub(crate) fn is_failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }
    pub(crate) fn error(&self) -> Option<BackendError> {
        self.first_error.lock().ok().and_then(|g| *g)
    }
    pub(crate) fn fail(&self, error: BackendError) {
        let mut slot = self.first_error.lock().unwrap_or_else(|e| e.into_inner());
        if matches!((&*slot, &error), (None, _) | (_, BackendError::Unknown))
            || (*slot == Some(BackendError::Cancelled) && error != BackendError::Cancelled)
        {
            *slot = Some(error);
        }
        drop(slot);
        self.failed.store(true, Ordering::Release);
        self.stop();
    }
    pub(crate) fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        if let Ok(h) = self.interrupts.lock() {
            h.iter().for_each(rusqlite::InterruptHandle::interrupt);
        }
    }
    /// SQLite forgets interrupts between statements. On abort keep
    /// interrupting all scratch connections until no peer can use them.
    pub(crate) fn stop_and_drain<T>(&self, workers: &[std::thread::ScopedJoinHandle<'_, T>]) {
        self.stop();
        while workers.iter().any(|worker| !worker.is_finished()) {
            std::thread::sleep(Duration::from_millis(20));
            self.stop();
        }
    }
    fn register_interrupt(&self, handle: rusqlite::InterruptHandle) {
        if let Ok(mut handles) = self.interrupts.lock() {
            if self.stopped.load(Ordering::Acquire) {
                handle.interrupt();
            }
            handles.push(handle);
        }
    }
}

/// Connection-local state owned by one peer (or the SQLite checker thread).
pub(crate) struct PeerState<'a> {
    pub reader: &'a Reader<'a>,
    pinned: PinnedPack,
    scratch: Option<Scratch>,
    fatal: Arc<FatalState>,
}

impl<'a> PeerState<'a> {
    pub(crate) fn new(reader: &'a Reader<'a>, fatal: Arc<FatalState>) -> Self {
        Self {
            reader,
            pinned: None,
            scratch: None,
            fatal,
        }
    }
    pub(crate) fn scratch(&mut self) -> Result<&mut Scratch, BackendError> {
        if self.scratch.is_none() {
            let scratch = Scratch::new().map_err(|_| BackendError::Capacity)?;
            self.fatal.register_interrupt(scratch.interrupt_handle());
            self.scratch = Some(scratch);
        }
        if self.fatal.stopped.load(Ordering::Acquire) {
            return Err(self.fatal.error().unwrap_or(BackendError::Cancelled));
        }
        self.scratch.as_mut().ok_or(BackendError::Capacity)
    }
    pub(super) fn packs(
        &mut self,
        window: Window,
        options: Options<'_>,
    ) -> Result<Packs, BackendError> {
        options.check()?;
        let packs = if window.packs.is_empty() {
            match window.pinned_pack {
                None => Packs::new(),
                Some(pid) => Packs::from([self
                    .pinned
                    .take()
                    .filter(|(id, _)| *id == pid)
                    .ok_or(BackendError::Integrity)?]),
            }
        } else {
            window.prepared.unwrap_or_else(|| {
                fetch_packs_shared(
                    self.reader.reads(),
                    &window.packs,
                    options,
                    self.reader.shared_packs().as_ref(),
                )
            })
        };
        options.check()?;
        if let Some(pid) = window.pinned_pack.filter(|_| window.keep_pinned) {
            self.pinned = Some((pid, packs.get(&pid).ok_or(BackendError::Integrity)?.clone()));
        }
        Ok(packs)
    }
}

pub(crate) type PeerJob = Box<dyn FnOnce(&mut PeerState<'_>, Options<'_>) + Send>;
type Read = Box<dyn FnOnce(&dyn ObjectReads, Options<'_>) + Send>;

struct Ticket<T> {
    inner: Receiver<Result<T, BackendError>>,
    done: Option<T>,
    peer: usize,
    exclusive: bool,
}

pub(crate) struct Pipeline<'a> {
    options: Options<'a>,
    inboxes: Vec<SyncSender<PeerJob>>,
    fatal: Arc<FatalState>,
    local: Option<(&'a dyn ObjectReads, Receiver<Option<Read>>)>,
}

impl<'a> Pipeline<'a> {
    pub fn local<T>(
        view: &dyn View,
        policy: StoragePolicy,
        ceiling: i64,
        options: Options<'_>,
        shared: Option<SharedContext>,
        run: impl FnOnce(&mut Pipeline<'_>) -> Result<T, BackendError>,
    ) -> Result<T, BackendError> {
        std::thread::scope(|scope| {
            let (jobs, queue) = mpsc::sync_channel::<PeerJob>(1);
            let (events, receive) = mpsc::channel();
            let fatal = FatalState::new(Arc::new(AtomicBool::new(false)));
            let worker_stop = fatal.clone();
            let worker = std::thread::Builder::new()
                .name("verify-check".into())
                .spawn_scoped(scope, move || {
                    let read = LocalReads { events, options };
                    let reader = Reader::with_shared(&read, policy, ceiling, options, shared)
                        .map_err(|_| BackendError::Integrity)?;
                    let mut state = PeerState::new(&reader, worker_stop);
                    for job in queue {
                        options.check()?;
                        job(&mut state, options);
                        // FIFO completion and read requests share one wakeup channel.
                        let _ = read.events.send(None);
                    }
                    Ok(())
                })
                .map_err(|_| BackendError::Capacity)?;
            let mut pipeline = Pipeline {
                options,
                inboxes: vec![jobs],
                fatal: fatal.clone(),
                local: Some((view.content(), receive)),
            };
            let result = run(&mut pipeline);
            drop(pipeline);
            if result.is_err() {
                fatal.stop_and_drain(std::slice::from_ref(&worker));
            }
            let worker = worker.join().map_err(|_| BackendError::Unknown)?;
            result.and_then(|value| worker.map(|()| value))
        })
    }

    pub fn remote(
        options: Options<'a>,
        inboxes: Vec<SyncSender<PeerJob>>,
        fatal: Arc<FatalState>,
    ) -> Self {
        Self {
            options,
            inboxes,
            fatal,
            local: None,
        }
    }

    pub(super) fn batches<I: Send + 'static, T: Send + 'static>(
        &self,
        mut rows: impl Iterator<Item = Result<I, BackendError>>,
        size: usize,
        check: impl Fn(&mut PeerState<'_>, I) -> Result<T, BackendError> + Send + Copy + 'static,
        mut retire: impl FnMut(T),
    ) -> Result<(), BackendError> {
        let mut queue = self.ordered(|results: Vec<T>| results.into_iter().for_each(&mut retire));
        loop {
            self.options.check()?;
            let batch = rows.by_ref().take(size).collect::<Result<Vec<_>, _>>()?;
            if batch.is_empty() {
                return queue.finish();
            }
            queue.push(Window::default(), move |state, _, options| {
                batch
                    .into_iter()
                    .map(|row| {
                        options.check()?;
                        let result = check(state, row);
                        options.check()?;
                        result
                    })
                    .collect()
            })?;
        }
    }
    pub(super) fn is_remote(&self) -> bool {
        self.local.is_none()
    }
    pub(super) fn ordered<T: Send + 'static, F: FnMut(T)>(
        &self,
        retire: F,
    ) -> Ordered<'_, 'a, T, F> {
        Ordered {
            pipeline: self,
            pending: VecDeque::new(),
            continuation: None,
            retire,
        }
    }
}

/// One job per remote peer. A completed reply can wait in FIFO order while
/// its peer takes another job. The local owner may prepare one job ahead.
pub(super) struct Ordered<'p, 'a, T, F> {
    pipeline: &'p Pipeline<'a>,
    pending: VecDeque<Ticket<T>>,
    continuation: Option<usize>,
    retire: F,
}

impl<T: Send + 'static, F: FnMut(T)> Ordered<'_, '_, T, F> {
    fn available(&mut self, exclusive: bool) -> Result<Option<usize>, BackendError> {
        let p = self.pipeline;
        p.options.check()?;
        if let Some(err) = p.fatal.error() {
            return Err(err);
        }
        if self.pending.len() >= MAX_PENDING {
            return Ok(None);
        }
        if p.is_remote() {
            for t in self.pending.iter_mut().filter(|t| t.done.is_none()) {
                match t.inner.try_recv() {
                    Ok(result) => t.done = Some(result?),
                    Err(TryRecvError::Empty) => {}
                    Err(TryRecvError::Disconnected) => {
                        return Err(p.fatal.error().unwrap_or(BackendError::Closed))
                    }
                }
            }
        }
        let busy = |peer| {
            self.pending
                .iter()
                .any(|t| t.peer == peer && t.done.is_none())
        };
        if self
            .pending
            .iter()
            .any(|t| t.done.is_none() && (exclusive || t.exclusive))
        {
            return Ok(None);
        }
        if !p.is_remote() {
            return Ok((self.pending.len() < 2).then_some(0));
        }
        Ok(match self.continuation {
            Some(peer) => (!busy(peer)).then_some(peer),
            None => (0..p.inboxes.len()).find(|&peer| !busy(peer)),
        })
    }

    pub(super) fn push(
        &mut self,
        mut window: Window,
        check: impl FnOnce(&mut PeerState<'_>, Window, Options<'_>) -> Result<T, BackendError>
            + Send
            + 'static,
    ) -> Result<(), BackendError> {
        let p = self.pipeline;
        let exclusive = window.bytes > PACK_BYTES;
        let peer = loop {
            if let Some(peer) = self.available(exclusive)? {
                break peer;
            }
            self.retire_one()?;
        };
        // Slices of an inventory pack are contiguous. Only the next job
        // needs to remember the owner, even if the prior slice retired.
        self.continuation = window.keep_pinned.then_some(peer);
        if let Some((read, _)) = &p.local {
            if !window.packs.is_empty() {
                window.prepared = Some(fetch_packs_shared(*read, &window.packs, p.options, None));
            }
        }
        let (answer, inner) = mpsc::sync_channel(1);
        let job: PeerJob = Box::new(move |state, opts| {
            let result = opts.check().and_then(|()| check(state, window, opts));
            if let Err(err) = &result {
                state.fatal.fail(*err)
            }
            let _ = answer.send(result);
        });
        p.inboxes[peer]
            .send(job)
            .map_err(|_| p.fatal.error().unwrap_or(BackendError::Closed))?;
        self.pending.push_back(Ticket {
            inner,
            done: None,
            peer,
            exclusive,
        });
        Ok(())
    }

    fn retire_one(&mut self) -> Result<(), BackendError> {
        let p = self.pipeline;
        let ticket = self.pending.pop_front().ok_or(BackendError::Integrity)?;
        if let Some(value) = ticket.done {
            (self.retire)(value);
            return Ok(());
        }
        let result = loop {
            p.options.check()?;
            if let Some(err) = p.fatal.error() {
                return Err(err);
            }
            if let Some((read, events)) = &p.local {
                match events.recv_timeout(POLL) {
                    Ok(Some(req)) => req(*read, p.options),
                    Ok(None) => break ticket.inner.try_recv().map_err(|_| BackendError::Closed)?,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => return Err(BackendError::Closed),
                }
            } else {
                match ticket.inner.recv_timeout(POLL) {
                    Ok(result) => break result,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        return Err(p.fatal.error().unwrap_or(BackendError::Closed))
                    }
                }
            }
        };
        (self.retire)(result?);
        Ok(())
    }
    pub(super) fn finish(mut self) -> Result<(), BackendError> {
        while !self.pending.is_empty() {
            self.retire_one()?
        }
        Ok(())
    }
}

struct LocalReads<'a> {
    events: mpsc::Sender<Option<Read>>,
    options: Options<'a>,
}

impl LocalReads<'_> {
    fn ask<T: Send + 'static>(
        &self,
        read: impl FnOnce(&dyn ObjectReads, Options<'_>) -> Result<T, PersistenceError> + Send + 'static,
    ) -> Result<T, PersistenceError> {
        self.options.check()?;
        let (reply, answer) = mpsc::sync_channel(1);
        let msg: Read = Box::new(move |v, o| {
            let _ = reply.send(read(v, o));
        });
        self.events
            .send(Some(msg))
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        answer
            .recv()
            .map_err(|_| PersistenceError::BackendUnavailable)?
    }
}

impl ObjectReads for LocalReads<'_> {
    fn locate_rows(&self, ids: &[ObjectId]) -> LocationRows {
        let ids = ids.to_vec();
        self.ask(move |r, _| r.locate_rows(&ids))
    }
    fn location(&self, id: &ObjectId) -> Result<Option<ObjectLocation>, PersistenceError> {
        let id = *id;
        self.ask(move |r, _| r.location(&id))
    }
    fn packs(&self, reqs: &[PackRequest], _: Options<'_>) -> PackResults {
        let (n, reqs) = (reqs.len(), reqs.to_vec());
        self.ask(move |r, o| Ok(r.packs(&reqs, o)))
            .unwrap_or_else(|e| vec![Err(e); n])
    }
    fn inode_values(&self, ids: &[u32]) -> Result<Vec<InodeValueRow>, PersistenceError> {
        let ids = ids.to_vec();
        self.ask(move |r, _| r.inode_values(&ids))
    }
    fn signatures(&self) -> Result<Vec<SignatureRow>, PersistenceError> {
        self.ask(|r, _| r.signatures())
    }
}
