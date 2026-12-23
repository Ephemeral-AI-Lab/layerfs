//! Daemon-wide reader pool lent per demand, independent of mounted Workspace count.
use layerfs_history::WorkspaceId;
use layerfs_storage::{StorageError, StoragePolicy, StorageResult};
use std::{
    collections::BTreeMap,
    fmt,
    ops::Deref,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Condvar, Mutex,
    },
    time::{Duration, Instant},
};
use {
    super::reader::ReadSession,
    crate::store::{handle::Counts, PortError, StoreReader},
};

pub type ReaderFactory = Arc<dyn Fn(usize) -> StorageResult<StoreReader> + Send + Sync>;
/// Warm pooled readers kept idle once opened when all Workspaces have closed.
pub const POOL_MIN: usize = 2;
/// Maximum pooled Workspace readers (idle + lent + checking + opening + closing + quarantined + unknown openings).
pub const POOL_CAP: usize = 8;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReadAdmissionError {
    Capacity,
    Stopped,
    NoReaders,
    Poisoned,
}
impl fmt::Display for ReadAdmissionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Store read admission: {self:?}")
    }
}
impl std::error::Error for ReadAdmissionError {}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ReadServiceWork {
    pub stopping: bool,
    pub poisoned: bool,
    pub readers: usize,
    pub lent: usize,
    pub quarantined: usize,
    pub opening_failures: usize,
    pub requests: u64,
    pub lock_wait_ns: u64,
}

struct State {
    control: Option<Arc<ReadSession>>,
    mounted: BTreeMap<WorkspaceId, Arc<AtomicBool>>,
    idle: Vec<Arc<ReadSession>>,
    lent: BTreeMap<usize, Arc<ReadSession>>,
    checking: BTreeMap<usize, Arc<ReadSession>>,
    opening: usize,
    closing: usize,
    quarantined: Vec<Arc<ReadSession>>,
    opening_failures: Vec<(usize, Arc<PortError>)>,
    next: usize,
    stopping: bool,
    retired_requests: u64,
    retired_wait_ns: u64,
}
impl State {
    fn used_slots(&self) -> usize {
        self.idle.len()
            + self.lent.len()
            + self.checking.len()
            + self.opening
            + self.closing
            + self.quarantined.len()
            + self.opening_failures.len()
    }
    fn pool_exhausted(&self, pool_cap: usize) -> bool {
        self.idle.is_empty()
            && self.lent.is_empty()
            && self.checking.is_empty()
            && self.opening == 0
            && self.closing == 0
            && self.used_slots() >= pool_cap
    }
    fn sessions(&self) -> Vec<Arc<ReadSession>> {
        let mut all = Vec::with_capacity(
            self.control.iter().count()
                + self.idle.len()
                + self.lent.len()
                + self.checking.len()
                + self.quarantined.len(),
        );
        all.extend(self.control.iter().cloned());
        all.extend(self.idle.iter().cloned());
        all.extend(self.lent.values().cloned());
        all.extend(self.checking.values().cloned());
        all.extend(self.quarantined.iter().cloned());
        all
    }
    fn retire(&mut self, session: &ReadSession) {
        self.retired_requests = self
            .retired_requests
            .saturating_add(session.requests.load(Ordering::Relaxed));
        self.retired_wait_ns = self
            .retired_wait_ns
            .saturating_add(session.wait_ns.load(Ordering::Relaxed));
    }
}

pub(crate) struct ReadSet {
    state: Mutex<State>,
    ready: Condvar,
    pool_wait_ns: AtomicU64,
    factory: ReaderFactory,
    counts: Arc<Counts>,
    capacity: usize,
    pool_cap: usize,
    policy: StoragePolicy,
    shared: bool,
    opening_control: Mutex<()>,
    prefill_claimed: AtomicBool,
}

struct OpeningGuard<'a> {
    state: &'a Mutex<State>,
    ready: &'a Condvar,
    active: bool,
}
impl Drop for OpeningGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.opening -= 1;
            self.ready.notify_all();
        }
    }
}

struct CheckingGuard<'a> {
    set: &'a ReadSet,
    index: usize,
    active: bool,
}
impl Drop for CheckingGuard<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let to_close = {
            let mut state = self.set.state.lock().unwrap_or_else(|p| p.into_inner());
            match state.checking.remove(&self.index) {
                Some(session) if session.quarantined() => {
                    state.quarantined.push(session);
                    None
                }
                Some(session) => {
                    state.closing += 1;
                    Some(session)
                }
                None => None,
            }
        };
        if let Some(session) = to_close {
            close_sessions_outside_lock(self.set, vec![session]);
        }
        self.set.ready.notify_all();
    }
}

struct ClosingGuard<'a> {
    state: &'a Mutex<State>,
    ready: &'a Condvar,
    count: usize,
}
impl Drop for ClosingGuard<'_> {
    fn drop(&mut self) {
        if self.count > 0 {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.closing -= self.count;
            self.ready.notify_all();
        }
    }
}

/// The caller removed `sessions` from the pool and added their count to
/// `state.closing` under the lock. Slots are released only after every
/// connection has closed.
fn close_sessions_outside_lock(set: &ReadSet, sessions: Vec<Arc<ReadSession>>) {
    let mut guard = ClosingGuard {
        state: &set.state,
        ready: &set.ready,
        count: sessions.len(),
    };
    if guard.count == 0 {
        return;
    }
    for session in &sessions {
        let _ = session.close();
    }
    let mut state = set.state.lock().unwrap_or_else(|p| p.into_inner());
    for session in sessions {
        if session.failure().is_some() {
            if session.index == 0 && state.control.is_none() {
                state.control = Some(session);
            } else if session.index != 0 {
                state.quarantined.push(session);
            }
        } else {
            state.retire(&session);
        }
    }
    state.closing -= guard.count;
    guard.count = 0;
    set.ready.notify_all();
}

/// One pool reader lent to a single demand; returning it happens in `Drop`.
pub(crate) struct ReaderLease {
    set: Arc<ReadSet>,
    session: Option<Arc<ReadSession>>,
}
impl Deref for ReaderLease {
    type Target = ReadSession;
    fn deref(&self) -> &ReadSession {
        self.session.as_ref().expect("a live lease holds a session")
    }
}
impl Drop for ReaderLease {
    fn drop(&mut self) {
        let Some(session) = self.session.take() else {
            return;
        };
        let mut state = self
            .set
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.lent.remove(&session.index);
        if session.quarantined() {
            state.quarantined.push(session);
            self.set.ready.notify_all();
        } else if state.stopping || (state.mounted.is_empty() && state.idle.len() >= POOL_MIN) {
            state.closing += 1;
            drop(state);
            close_sessions_outside_lock(&self.set, vec![session]);
        } else {
            state.idle.push(session);
            self.set.ready.notify_one();
        }
    }
}

impl ReadSet {
    /// `control`, when given, is the control reader opened at start; without
    /// one, it opens at its first use ([`Self::control`]). Pool readers open
    /// lazily under demand (or once ahead of readiness via [`Self::prefill`]).
    pub fn new(
        control: Option<StoreReader>,
        factory: ReaderFactory,
        counts: Arc<Counts>,
        (capacity, policy, shared): (usize, StoragePolicy, bool),
    ) -> Arc<Self> {
        let control = control.map(|control| Arc::new(ReadSession::new(0, control, counts.clone())));
        Arc::new(Self {
            state: Mutex::new(State {
                control,
                mounted: BTreeMap::new(),
                idle: Vec::new(),
                lent: BTreeMap::new(),
                checking: BTreeMap::new(),
                opening: 0,
                closing: 0,
                quarantined: Vec::new(),
                opening_failures: Vec::new(),
                next: 1,
                stopping: false,
                retired_requests: 0,
                retired_wait_ns: 0,
            }),
            ready: Condvar::new(),
            pool_wait_ns: AtomicU64::new(0),
            factory,
            counts,
            capacity,
            pool_cap: POOL_CAP,
            policy,
            shared,
            opening_control: Mutex::new(()),
            prefill_claimed: AtomicBool::new(false),
        })
    }

    /// Opens one idle reader after readiness on shared readers (PostgreSQL,
    /// #64). Once per Store, only when the pool is still empty and has room;
    /// an unknown-outcome failure consumes one pool slot for the daemon's life.
    pub fn prefill(&self) -> Option<Result<(), Arc<PortError>>> {
        if !self.shared || self.prefill_claimed.swap(true, Ordering::SeqCst) {
            return None;
        }
        let poisoned = Arc::new(PortError::Storage(StorageError::Integrity(
            "reader set poisoned",
        )));
        let index = {
            let mut state = match self.state.lock() {
                Ok(state) => state,
                Err(_) => return Some(Err(poisoned)),
            };
            if state.stopping || !state.idle.is_empty() || state.used_slots() >= self.pool_cap {
                return None;
            }
            let index = state.next;
            let Some(next) = index.checked_add(1) else {
                return Some(Err(Arc::new(PortError::Storage(StorageError::Integrity(
                    "reader identity exhausted",
                )))));
            };
            state.next = next;
            state.opening += 1;
            index
        };
        let mut opening_guard = OpeningGuard {
            state: &self.state,
            ready: &self.ready,
            active: true,
        };
        let opened =
            (self.factory)(index).and_then(|reader| match reader.storage.policy() == self.policy {
                true => Ok(reader),
                false => Err(StorageError::Integrity("idle reader policy")),
            });
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(poison) => {
                let mut state = poison.into_inner();
                state.opening -= 1;
                opening_guard.active = false;
                self.ready.notify_all();
                drop(state);
                drop(opened);
                return Some(Err(poisoned));
            }
        };
        state.opening -= 1;
        opening_guard.active = false;
        match opened {
            Ok(reader) => {
                if state.stopping || state.used_slots() >= self.pool_cap {
                    state.closing += 1;
                    drop(state);
                    let mut closing_guard = ClosingGuard {
                        state: &self.state,
                        ready: &self.ready,
                        count: 1,
                    };
                    drop(reader);
                    let mut state = self
                        .state
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner());
                    state.closing -= 1;
                    closing_guard.count = 0;
                    self.ready.notify_all();
                    return Some(Ok(()));
                }
                let session = Arc::new(ReadSession::new(index, reader, self.counts.clone()));
                state.idle.push(session);
                self.counts
                    .readers_prefilled
                    .fetch_add(1, Ordering::Relaxed);
                self.ready.notify_one();
                Some(Ok(()))
            }
            Err(error) => {
                self.counts.prefill_failures.fetch_add(1, Ordering::Relaxed);
                let unknown = error.is_unknown_outcome();
                let error = Arc::new(PortError::Storage(error));
                if unknown {
                    state.opening_failures.push((index, error.clone()));
                    self.ready.notify_all();
                } else {
                    self.ready.notify_one();
                }
                Some(Err(error))
            }
        }
    }

    /// Registers a mounted Workspace's liveness token; pool connections open
    /// per demand, never at mount.
    pub fn mount(&self, workspace: WorkspaceId, _pooled: bool) -> Result<(), Arc<PortError>> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| Arc::new(PortError::Poisoned))?;
        if state.stopping || state.mounted.contains_key(&workspace) {
            return Err(Arc::new(PortError::ReadAdmission(
                ReadAdmissionError::Stopped,
            )));
        }
        if state.mounted.len() >= self.capacity {
            return Err(Arc::new(PortError::ReadAdmission(
                ReadAdmissionError::Capacity,
            )));
        }
        if state.pool_exhausted(self.pool_cap) {
            return Err(Arc::new(PortError::ReadAdmission(
                ReadAdmissionError::NoReaders,
            )));
        }
        state
            .mounted
            .insert(workspace, Arc::new(AtomicBool::new(true)));
        Ok(())
    }

    pub fn token(&self, workspace: WorkspaceId) -> Result<Arc<AtomicBool>, ReadAdmissionError> {
        let state = self
            .state
            .lock()
            .map_err(|_| ReadAdmissionError::Poisoned)?;
        if state.stopping {
            return Err(ReadAdmissionError::Stopped);
        }
        state
            .mounted
            .get(&workspace)
            .cloned()
            .ok_or(ReadAdmissionError::NoReaders)
    }

    pub fn borrow(self: &Arc<Self>, live: &Arc<AtomicBool>) -> Result<ReaderLease, Arc<PortError>> {
        loop {
            let mut state = self
                .state
                .lock()
                .map_err(|_| Arc::new(PortError::Poisoned))?;
            if state.stopping {
                return Err(Arc::new(PortError::ReadAdmission(
                    ReadAdmissionError::Stopped,
                )));
            }
            if !live.load(Ordering::Acquire) {
                return Err(Arc::new(PortError::ReadAdmission(
                    ReadAdmissionError::NoReaders,
                )));
            }
            if let Some(candidate) = state.idle.pop() {
                state.checking.insert(candidate.index, candidate.clone());
                drop(state);
                let mut checking_guard = CheckingGuard {
                    set: self,
                    index: candidate.index,
                    active: true,
                };
                let ok = candidate.usable();
                let mut state = self
                    .state
                    .lock()
                    .map_err(|_| Arc::new(PortError::Poisoned))?;
                state.checking.remove(&candidate.index);
                checking_guard.active = false;
                if !ok {
                    if candidate.quarantined() {
                        state.quarantined.push(candidate);
                        self.ready.notify_all();
                        continue;
                    }
                    state.closing += 1;
                    drop(state);
                    close_sessions_outside_lock(self, vec![candidate]);
                    continue;
                }
                if state.stopping {
                    state.closing += 1;
                    drop(state);
                    close_sessions_outside_lock(self, vec![candidate]);
                    return Err(Arc::new(PortError::ReadAdmission(
                        ReadAdmissionError::Stopped,
                    )));
                }
                if !live.load(Ordering::Acquire) {
                    if state.mounted.is_empty() && state.idle.len() >= POOL_MIN {
                        state.closing += 1;
                        drop(state);
                        close_sessions_outside_lock(self, vec![candidate]);
                    } else {
                        state.idle.push(candidate);
                        self.ready.notify_one();
                    }
                    return Err(Arc::new(PortError::ReadAdmission(
                        ReadAdmissionError::NoReaders,
                    )));
                }
                state.lent.insert(candidate.index, candidate.clone());
                self.counts.readers_reused.fetch_add(1, Ordering::Relaxed);
                return Ok(ReaderLease {
                    set: self.clone(),
                    session: Some(candidate),
                });
            } else if state.used_slots() < self.pool_cap {
                let index = state.next;
                let Some(next) = index.checked_add(1) else {
                    return Err(Arc::new(PortError::Storage(StorageError::Integrity(
                        "reader identity exhausted",
                    ))));
                };
                state.next = next;
                state.opening += 1;
                drop(state);
                let mut opening_guard = OpeningGuard {
                    state: &self.state,
                    ready: &self.ready,
                    active: true,
                };
                self.counts.readers_opened.fetch_add(1, Ordering::Relaxed);
                let opened = (self.factory)(index).and_then(|reader| {
                    if reader.storage.policy() != self.policy {
                        return Err(StorageError::Integrity("Workspace reader policy"));
                    }
                    Ok(reader)
                });
                let mut state = self
                    .state
                    .lock()
                    .map_err(|_| Arc::new(PortError::Poisoned))?;
                state.opening -= 1;
                opening_guard.active = false;
                match opened {
                    Ok(reader) => {
                        let session =
                            Arc::new(ReadSession::new(index, reader, self.counts.clone()));
                        if state.stopping {
                            state.closing += 1;
                            drop(state);
                            close_sessions_outside_lock(self, vec![session]);
                            return Err(Arc::new(PortError::ReadAdmission(
                                ReadAdmissionError::Stopped,
                            )));
                        }
                        if !live.load(Ordering::Acquire) {
                            if state.mounted.is_empty() && state.idle.len() >= POOL_MIN {
                                state.closing += 1;
                                drop(state);
                                close_sessions_outside_lock(self, vec![session]);
                            } else {
                                state.idle.push(session);
                                self.ready.notify_one();
                            }
                            return Err(Arc::new(PortError::ReadAdmission(
                                ReadAdmissionError::NoReaders,
                            )));
                        }
                        state.lent.insert(index, session.clone());
                        return Ok(ReaderLease {
                            set: self.clone(),
                            session: Some(session),
                        });
                    }
                    Err(error) => {
                        let unknown = error.is_unknown_outcome();
                        let error = Arc::new(PortError::Storage(error));
                        if unknown {
                            state.opening_failures.push((index, error.clone()));
                            self.ready.notify_all();
                        } else {
                            self.ready.notify_one();
                        }
                        return Err(error);
                    }
                }
            } else {
                if state.pool_exhausted(self.pool_cap) {
                    return Err(Arc::new(PortError::ReadAdmission(
                        ReadAdmissionError::NoReaders,
                    )));
                }
                let wait_start = Instant::now();
                let (next_state, _) = self
                    .ready
                    .wait_timeout(state, Duration::from_secs(1))
                    .map_err(|_| Arc::new(PortError::Poisoned))?;
                state = next_state;
                drop(state);
                let elapsed = wait_start.elapsed();
                layerfs_telemetry::timer::waits::add(
                    layerfs_telemetry::timer::waits::Wait::ReadSession,
                    elapsed,
                );
                self.pool_wait_ns.fetch_add(
                    elapsed.as_nanos().min(u64::MAX as u128) as u64,
                    Ordering::Relaxed,
                );
            }
        }
    }

    /// The control reader (session 0), opened here at its first use when the
    /// Store did not open it at start (#64). Never part of the pool's slots.
    pub fn control(&self) -> Result<Arc<ReadSession>, Arc<PortError>> {
        let admission = |error| Arc::new(PortError::ReadAdmission(error));
        {
            let state = self
                .state
                .lock()
                .map_err(|_| Arc::new(PortError::Poisoned))?;
            if state.stopping {
                return Err(admission(ReadAdmissionError::Stopped));
            }
            if let Some(control) = &state.control {
                return Ok(control.clone());
            }
        }
        let _opening = self
            .opening_control
            .lock()
            .map_err(|_| Arc::new(PortError::Poisoned))?;
        {
            let state = self
                .state
                .lock()
                .map_err(|_| Arc::new(PortError::Poisoned))?;
            if state.stopping {
                return Err(admission(ReadAdmissionError::Stopped));
            }
            if let Some(control) = &state.control {
                return Ok(control.clone());
            }
        }
        let reader = (self.factory)(0).map_err(|error| Arc::new(PortError::Storage(error)))?;
        if reader.storage.policy() != self.policy {
            return Err(Arc::new(PortError::Storage(StorageError::Integrity(
                "control reader policy",
            ))));
        }
        let session = Arc::new(ReadSession::new(0, reader, self.counts.clone()));
        let mut state = self
            .state
            .lock()
            .map_err(|_| Arc::new(PortError::Poisoned))?;
        if state.stopping {
            drop(state);
            session.close()?;
            return Err(admission(ReadAdmissionError::Stopped));
        }
        state.control = Some(session.clone());
        Ok(session)
    }

    pub fn close(self: &Arc<Self>, workspace: WorkspaceId) -> Result<(), Arc<PortError>> {
        let to_close = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| Arc::new(PortError::Poisoned))?;
            if let Some(live) = state.mounted.remove(&workspace) {
                live.store(false, Ordering::Release);
            }
            if state.mounted.is_empty() && state.idle.len() > POOL_MIN {
                let excess = state.idle.len() - POOL_MIN;
                let removed: Vec<_> = state.idle.drain(..excess).collect();
                state.closing += removed.len();
                removed
            } else {
                Vec::new()
            }
        };
        if !to_close.is_empty() {
            close_sessions_outside_lock(self, to_close);
        }
        self.ready.notify_all();
        Ok(())
    }

    pub fn work(&self) -> ReadServiceWork {
        let (mut work, sessions, pool_wait_ns) = {
            let (state, poisoned) = match self.state.lock() {
                Ok(state) => (state, false),
                Err(poison) => (poison.into_inner(), true),
            };
            (
                ReadServiceWork {
                    stopping: state.stopping || poisoned,
                    poisoned,
                    readers: state.control.iter().count()
                        + state.idle.len()
                        + state.lent.len()
                        + state.checking.len()
                        + state.quarantined.len(),
                    lent: state.lent.len(),
                    opening_failures: state.opening_failures.len(),
                    requests: state.retired_requests,
                    lock_wait_ns: state.retired_wait_ns,
                    ..ReadServiceWork::default()
                },
                state.sessions(),
                self.pool_wait_ns.load(Ordering::Relaxed),
            )
        };
        work.lock_wait_ns = work.lock_wait_ns.saturating_add(pool_wait_ns);
        for session in sessions {
            work.quarantined += usize::from(session.quarantined());
            work.requests = work
                .requests
                .saturating_add(session.requests.load(Ordering::Relaxed));
            work.lock_wait_ns = work
                .lock_wait_ns
                .saturating_add(session.wait_ns.load(Ordering::Relaxed));
        }
        work
    }

    pub fn storage_diagnostics(&self, index: usize) -> Option<layerfs_storage::Diagnostics> {
        let found = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            state
                .sessions()
                .into_iter()
                .find(|session| session.index == index)
        };
        found?.diagnostics()
    }

    pub fn failures(&self) -> Vec<(usize, Arc<PortError>)> {
        let (sessions, mut failures) = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            (state.sessions(), state.opening_failures.clone())
        };
        failures.extend(
            sessions
                .into_iter()
                .filter_map(|session| session.failure().map(|error| (session.index, error))),
        );
        failures.sort_by_key(|(index, _)| *index);
        failures
    }

    pub fn stop(self: &Arc<Self>) {
        let (to_close, control_to_close) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if state.stopping {
                return;
            }
            state.stopping = true;
            for (_, live) in std::mem::take(&mut state.mounted) {
                live.store(false, Ordering::Release);
            }
            let to_close: Vec<_> = state.idle.drain(..).collect();
            state.closing += to_close.len();
            let control_to_close = match &state.control {
                Some(control) if !control.quarantined() => state.control.take(),
                _ => None,
            };
            self.ready.notify_all();
            (to_close, control_to_close)
        };
        close_sessions_outside_lock(self, to_close);
        if let Some(control) = control_to_close {
            let _ = control.close();
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if control.failure().is_some() {
                state.control = Some(control);
            } else {
                state.retire(&control);
            }
            self.ready.notify_all();
        }
    }
}
