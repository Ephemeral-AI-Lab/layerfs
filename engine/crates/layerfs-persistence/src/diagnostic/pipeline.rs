//! Bounded windows between the snapshot coordinator and connection-owning peers.
use super::reader::{
    fetch_packs_shared, LocationRows, Locations, LocatorMatch, ObjectReads, PackRequest,
    PackResults, Packs, Reader, PACK_BYTES,
};
use super::shared::{CachedPack, SharedContext, SharedLocator, SharedPacks};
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
pub(in crate::diagnostic) const IN_FLIGHT_BYTES: usize = 64 * 1024 * 1024;
pub(in crate::diagnostic) const MAX_PENDING: usize = 6;
const POLL: Duration = Duration::from_millis(5);
type PinnedPack = Option<(i64, Result<CachedPack, PersistenceError>)>;
type Prepared = (Locations, Packs, bool);

#[derive(Default)]
pub(crate) struct Window {
    pub ids: Vec<ObjectId>,
    pub packs: Vec<PackRequest>,
    pub bytes: usize,
    pub pinned_pack: Option<i64>,
    pub keep_pinned: bool,
    pub(super) locations: Option<Locations>,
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
    local_prepared: Option<Prepared>,
    scratch: Option<Scratch>,
    fatal: Option<Arc<FatalState>>,
}

impl<'a> PeerState<'a> {
    pub(crate) fn new(reader: &'a Reader<'a>, fatal: Option<Arc<FatalState>>) -> Self {
        Self {
            reader,
            pinned: None,
            local_prepared: None,
            scratch: None,
            fatal,
        }
    }
    pub(crate) fn scratch(&mut self) -> Result<&mut Scratch, BackendError> {
        if self.scratch.is_none() {
            let scratch = Scratch::new().map_err(|_| BackendError::Capacity)?;
            if let Some(fatal) = &self.fatal {
                fatal.register_interrupt(scratch.interrupt_handle());
                if fatal.stopped.load(Ordering::Acquire) {
                    return Err(fatal.error().unwrap_or(BackendError::Cancelled));
                }
            }
            self.scratch = Some(scratch);
        }
        self.scratch.as_mut().ok_or(BackendError::Capacity)
    }
    /// Fetches (or reuses the pinned pack for) `window` and installs it on `reader`.
    pub(in crate::diagnostic) fn stage_window(
        &mut self,
        mut window: Window,
        options: Options<'_>,
    ) -> Result<(Packs, bool), BackendError> {
        let (locations, packs, audit) = match self.local_prepared.take() {
            Some(prepared) => prepared,
            None => fetch_window(
                self.reader.reads(),
                self.reader.shared_locations().as_ref(),
                self.reader.shared_packs().as_ref(),
                &mut self.pinned,
                &mut window,
                options,
            )?,
        };
        if let (true, Some(pid)) = (window.keep_pinned, window.pinned_pack) {
            if let Some(entry) = packs.get(&pid) {
                self.pinned = Some((pid, entry.clone()));
            }
        }
        let returned = if audit || window.pinned_pack.is_some() {
            packs.clone()
        } else {
            Packs::new()
        };
        self.reader.stage(locations, packs);
        Ok((returned, audit))
    }
}

fn fetch_window(
    read: &dyn ObjectReads,
    shared_loc: Option<&SharedLocator<LocatorMatch>>,
    shared_packs: Option<&SharedPacks>,
    pinned: &mut PinnedPack,
    window: &mut Window,
    options: Options<'_>,
) -> Result<Prepared, BackendError> {
    let reuse = window
        .pinned_pack
        .and_then(|pid| pinned.take().filter(|(h, _)| *h == pid));
    let had_locations = window.locations.is_some();
    let mut locations = window.locations.take().unwrap_or_default();
    if !had_locations && !window.ids.is_empty() {
        locations.fetch_shared(read, &window.ids, options, shared_loc);
    }
    options.check()?;
    if let Some((pid, entry)) = reuse {
        return Ok((locations, Packs::from([(pid, entry)]), false));
    }
    let audit = !window.packs.is_empty();
    let mut bytes = 0usize;
    let requests = if audit {
        window.packs.clone()
    } else {
        locations
            .packs(&window.ids)
            .into_iter()
            .enumerate()
            .take_while(|&(i, (_, len))| {
                bytes = bytes.saturating_add(len);
                i == 0 || bytes <= PACK_BYTES
            })
            .map(|(_, req)| req)
            .collect()
    };
    if requests.is_empty() {
        return Ok((locations, Packs::new(), false));
    }
    let packs = fetch_packs_shared(read, &requests, options, shared_packs);
    options.check()?;
    if audit {
        for err in packs.values().filter_map(|r| r.as_ref().err()) {
            match err {
                PersistenceError::Uncertain => return Err(BackendError::Unknown),
                PersistenceError::BackendUnavailable => return Err(BackendError::Closed),
                _ => {}
            }
        }
    }
    Ok((locations, packs, audit))
}

pub(crate) type PeerJob = Box<dyn FnOnce(&mut PeerState<'_>, Options<'_>) + Send>;
type Read = Box<dyn FnOnce(&dyn ObjectReads, Options<'_>) + Send>;

pub(crate) struct Ticket<T> {
    inner: Receiver<Result<T, BackendError>>,
    done: Option<Result<T, BackendError>>,
    peer: usize,
    bytes: usize,
    releases_pin: Option<i64>,
    owns_pin: bool,
}

pub(crate) struct Pipeline<'a> {
    options: Options<'a>,
    inboxes: Vec<SyncSender<PeerJob>>,
    idle: Vec<bool>,
    in_flight_bytes: usize,
    in_flight_windows: usize,
    pinned: Option<(i64, usize, usize)>,
    fatal: Option<Arc<FatalState>>,
    local: Option<(&'a dyn ObjectReads, Receiver<Read>)>,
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
            let worker = std::thread::Builder::new()
                .name("verify-check".into())
                .spawn_scoped(scope, move || {
                    let read = LocalReads { events, options };
                    let reader = Reader::with_shared(&read, policy, ceiling, options, shared)
                        .map_err(|_| BackendError::Integrity)?;
                    let mut state = PeerState::new(&reader, None);
                    for job in queue {
                        options.check()?;
                        job(&mut state, options);
                    }
                    Ok(())
                })
                .map_err(|_| BackendError::Capacity)?;
            let mut pipeline = Pipeline {
                options,
                inboxes: vec![jobs],
                idle: vec![true],
                in_flight_bytes: 0,
                in_flight_windows: 0,
                pinned: None,
                fatal: None,
                local: Some((view.content(), receive)),
            };
            let result = run(&mut pipeline);
            drop(pipeline);
            let worker = worker.join().map_err(|_| BackendError::Unknown)?;
            result.and_then(|value| worker.map(|()| value))
        })
    }

    pub fn remote(
        options: Options<'a>,
        inboxes: Vec<SyncSender<PeerJob>>,
        fatal: Arc<FatalState>,
    ) -> Self {
        let idle = vec![true; inboxes.len()];
        Self {
            options,
            inboxes,
            idle,
            in_flight_bytes: 0,
            in_flight_windows: 0,
            pinned: None,
            fatal: Some(fatal),
            local: None,
        }
    }

    pub(super) fn is_remote(&self) -> bool {
        self.local.is_none()
    }
    fn fatal_err(&self) -> Option<BackendError> {
        self.fatal.as_ref().and_then(|f| f.error())
    }
    fn select_peer(&self, window: &Window) -> Option<usize> {
        if self.local.is_some() {
            return (self.in_flight_windows < 2).then_some(0);
        }
        if let (Some(pid), Some(&(held, peer, _))) = (window.pinned_pack, self.pinned.as_ref()) {
            return (held == pid && self.idle[peer]).then_some(peer);
        }
        if window.bytes > PACK_BYTES {
            return self.idle.iter().all(|&f| f).then_some(0);
        }
        self.idle.iter().position(|&f| f)
    }

    pub fn can_fit(&self, window: &Window) -> bool {
        if self.fatal.as_ref().is_some_and(|f| f.is_failed()) {
            return false;
        }
        if self.local.is_some() {
            return self.in_flight_windows < 2;
        }
        let cont = self
            .pinned
            .is_some_and(|(p, _, _)| Some(p) == window.pinned_pack);
        let bytes = if cont { 0 } else { window.bytes };
        (self.in_flight_bytes == 0 || self.in_flight_bytes.saturating_add(bytes) <= IN_FLIGHT_BYTES)
            && self.select_peer(window).is_some()
    }

    pub fn submit<T: Send + 'static>(
        &mut self,
        mut window: Window,
        check: impl FnOnce(&mut PeerState<'_>, Window, Options<'_>) -> Result<T, BackendError>
            + Send
            + 'static,
    ) -> Result<Ticket<T>, BackendError> {
        if let Some(error) = self.fatal_err() {
            return Err(error);
        }
        self.options.check()?;
        let peer = self.select_peer(&window).ok_or(BackendError::Capacity)?;
        let (pinned_pack, keep_pinned) = (window.pinned_pack, window.keep_pinned);
        let cont = self.pinned.is_some_and(|(p, _, _)| Some(p) == pinned_pack);
        let charge = if cont { 0 } else { window.bytes };
        let releases_pin = (!keep_pinned).then_some(pinned_pack).flatten();
        let local_prepared = match &self.local {
            Some((read, _)) if !(pinned_pack.is_some() && window.packs.is_empty()) => Some(
                fetch_window(*read, None, None, &mut None, &mut window, self.options)?,
            ),
            _ => None,
        };
        let (answer, inner) = mpsc::sync_channel(1);
        let job: PeerJob = Box::new(move |state, opts| {
            state.local_prepared = local_prepared;
            let res = opts.check().and_then(|()| check(state, window, opts));
            state.local_prepared = None;
            if let (Err(err), Some(fatal)) = (&res, &state.fatal) {
                fatal.fail(*err);
            }
            let _ = answer.send(res);
        });
        if self.inboxes[peer].send(job).is_err() {
            return Err(self.fatal_err().unwrap_or(BackendError::Closed));
        }
        if keep_pinned && !cont {
            self.pinned = pinned_pack.map(|pid| (pid, peer, charge));
        }
        self.idle[peer] = self.local.is_some();
        self.in_flight_windows += 1;
        let bytes = if keep_pinned {
            0
        } else if releases_pin.is_some() && cont {
            self.pinned.map_or(0, |(_, _, c)| c)
        } else {
            charge
        };
        if !cont {
            self.in_flight_bytes = self.in_flight_bytes.saturating_add(charge);
        }
        Ok(Ticket {
            inner,
            done: None,
            peer,
            bytes,
            releases_pin,
            owns_pin: keep_pinned,
        })
    }
    fn release(&mut self, peer: usize, bytes: usize, releases_pin: Option<i64>) {
        self.idle[peer] = true;
        self.in_flight_windows = self.in_flight_windows.saturating_sub(1);
        self.in_flight_bytes = self.in_flight_bytes.saturating_sub(bytes);
        if releases_pin.is_some_and(|p| self.pinned.is_some_and(|(h, _, _)| h == p)) {
            self.pinned = None;
        }
    }
    pub(super) fn poll_ready<T>(&mut self, pending: &mut VecDeque<Ticket<T>>) {
        if self.local.is_some() {
            return;
        }
        let fatal = self.fatal_err();
        for ticket in pending.iter_mut().filter(|t| t.done.is_none()) {
            let outcome = match ticket.inner.try_recv() {
                Ok(res) => Some(res),
                Err(TryRecvError::Disconnected) => Some(Err(fatal.unwrap_or(BackendError::Closed))),
                Err(TryRecvError::Empty) => None,
            };
            if let Some(res) = outcome {
                match res {
                    Ok(_) => {
                        ticket.done = Some(res);
                        self.release(ticket.peer, ticket.bytes, ticket.releases_pin);
                    }
                    Err(err) => {
                        if let Some(f) = &self.fatal {
                            f.fail(err);
                        }
                        ticket.done = Some(Err(err));
                        self.in_flight_windows = self.in_flight_windows.saturating_sub(1);
                        self.in_flight_bytes = self.in_flight_bytes.saturating_sub(ticket.bytes);
                        if let Some((_, peer, charge)) = self.pinned {
                            if peer == ticket.peer {
                                if ticket.owns_pin {
                                    self.in_flight_bytes =
                                        self.in_flight_bytes.saturating_sub(charge);
                                }
                                self.pinned = None;
                            }
                        }
                        self.idle[ticket.peer] = false;
                    }
                }
            }
        }
    }

    pub fn receive<T>(&mut self, ticket: Ticket<T>) -> Result<T, BackendError> {
        if let Some(result) = ticket.done {
            return result;
        }
        let result = match &self.local {
            None => loop {
                if let Some(err) = self.fatal_err() {
                    break Err(err);
                }
                self.options.check()?;
                match ticket.inner.recv_timeout(POLL) {
                    Ok(res) => break res,
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        break Err(self.fatal_err().unwrap_or(BackendError::Closed));
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            },
            Some((read, events)) => loop {
                self.options.check()?;
                match ticket.inner.try_recv() {
                    Ok(res) => break res,
                    Err(TryRecvError::Disconnected) => break Err(BackendError::Closed),
                    Err(TryRecvError::Empty) => {}
                }
                match events.recv_timeout(POLL) {
                    Ok(req) => req(*read, self.options),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break Err(BackendError::Closed),
                }
            },
        };
        self.release(ticket.peer, ticket.bytes, ticket.releases_pin);
        result
    }
}

struct LocalReads<'a> {
    events: mpsc::Sender<Read>,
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
            .send(msg)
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
