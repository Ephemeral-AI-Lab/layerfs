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
/// Maximum pooled Workspace readers (idle + lent + checking + opening + closing + unknown openings).
/// A quarantined session keeps its failure record but closes its connection and
/// gives its slot back.
pub const POOL_CAP: usize = 8;
/// Quarantined causes kept for reporting. Older causes retire into the
/// cumulative reader counters instead of growing the list without bound.
const QUARANTINE_CAUSES: usize = POOL_CAP;
/// Maximum time one demand waits for an in-flight post-readiness prefill
/// across all wakeups before opening another pooled reader.
const PREFILL_WAIT_LIMIT: Duration = Duration::from_secs(1);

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
    /// Set when a Workspace is closing; a demand sees it and refuses.
    mounted: BTreeMap<WorkspaceId, Arc<AtomicBool>>,
    idle: Vec<Arc<ReadSession>>,
    lent: BTreeMap<usize, Arc<ReadSession>>,
    /// Each lent session's mount closing token, so a Workspace close stops
    /// the demands it borrowed without touching another Workspace's reader.
    lent_owner: BTreeMap<usize, Arc<AtomicBool>>,
    checking: BTreeMap<usize, Arc<ReadSession>>,
    opening: usize,
    prefilling: bool,
    prefill_waiters: usize,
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
    fn remember_quarantined(&mut self, session: Arc<ReadSession>) {
        if self.quarantined.len() >= QUARANTINE_CAUSES {
            let old = self.quarantined.remove(0);
            self.retire(&old);
        }
        self.quarantined.push(session);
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
    /// The control reader's close flag, shared with read-ahead fetches that
    /// its client starts before the control reader itself is opened.
    control_closing: Arc<AtomicBool>,
}

struct OpeningGuard<'a> {
    state: &'a Mutex<State>,
    ready: &'a Condvar,
    prefill: bool,
    active: bool,
}
impl Drop for OpeningGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.opening -= 1;
            if self.prefill {
                state.prefilling = false;
            }
            self.ready.notify_all();
        }
    }
}

struct PrefillWaitGuard<'a> {
    state: &'a Mutex<State>,
    active: bool,
}
impl Drop for PrefillWaitGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.prefill_waiters = state.prefill_waiters.saturating_sub(1);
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
        if session.failure().is_none() {
            let _ = session.close();
        }
    }
    // A failed session's connection is closed here too: its cause is kept for
    // reporting, but its connection and pool slot are not held for the
    // daemon's life. `discard_connection` is idempotent, and a session that
    // failed while its close waited for a demand is caught here.
    for session in &sessions {
        if session.failure().is_some() {
            session.discard_connection();
        }
    }
    let mut state = set.state.lock().unwrap_or_else(|p| p.into_inner());
    for session in sessions {
        if session.failure().is_some() {
            if session.index == 0 && state.control.is_none() {
                state.control = Some(session);
            } else if session.index != 0 {
                state.remember_quarantined(session);
            }
        } else {
            state.retire(&session);
        }
    }
    state.closing -= guard.count;
    guard.count = 0;
    set.ready.notify_all();
}

/// Ends the running demands a closing mount borrowed: a reader that can stop
/// its connection is waited for up to the reader close grace and then stopped
/// (PostgreSQL); one that cannot is waited for until its demand returns
/// (SQLite). The caller marked every session closing while it held the pool
/// lock, so a demand that returns meanwhile cannot give it to another mount.
fn stop_demands(sessions: Vec<Arc<ReadSession>>) {
    for session in sessions {
        let _ = session.close();
    }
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
        state.lent_owner.remove(&session.index);
        if session.quarantined()
            || session.is_closing()
            || state.stopping
            || (state.mounted.is_empty() && state.idle.len() >= POOL_MIN)
        {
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
        let control_closing: Arc<AtomicBool> = Arc::default();
        let control = control.map(|control| {
            Arc::new(ReadSession::with_closing(
                0,
                control,
                counts.clone(),
                control_closing.clone(),
            ))
        });
        Arc::new(Self {
            state: Mutex::new(State {
                control,
                mounted: BTreeMap::new(),
                idle: Vec::new(),
                lent: BTreeMap::new(),
                lent_owner: BTreeMap::new(),
                checking: BTreeMap::new(),
                opening: 0,
                prefilling: false,
                prefill_waiters: 0,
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
            control_closing,
        })
    }

    /// Whether this Store's readers open without its publication lane: the
    /// shared ones (PostgreSQL) do; a SQLite one takes the lane to open, and
    /// its control reader was given to [`Self::new`] open.
    pub fn open_without_lane(&self) -> bool {
        self.shared
    }

    /// Whether a post-readiness idle reader prefill can still be claimed.
    pub fn should_prefill(&self) -> bool {
        self.shared && !self.prefill_claimed.load(Ordering::Acquire)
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
            state.prefilling = true;
            index
        };
        let mut opening_guard = OpeningGuard {
            state: &self.state,
            ready: &self.ready,
            prefill: true,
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
                state.prefilling = false;
                opening_guard.active = false;
                self.ready.notify_all();
                drop(state);
                drop(opened);
                return Some(Err(poisoned));
            }
        };
        state.opening -= 1;
        state.prefilling = false;
        opening_guard.active = false;
        match opened {
            Ok(reader) => {
                if state.stopping
                    || state.used_slots() >= self.pool_cap
                    || (state.mounted.is_empty() && state.idle.len() >= POOL_MIN)
                {
                    state.closing += 1;
                    self.ready.notify_all();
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
                self.ready.notify_all();
                Some(Ok(()))
            }
            Err(error) => {
                self.counts.prefill_failures.fetch_add(1, Ordering::Relaxed);
                let unknown = error.is_unknown_outcome();
                let error = Arc::new(PortError::Storage(error));
                if unknown {
                    state.opening_failures.push((index, error.clone()));
                }
                self.ready.notify_all();
                Some(Err(error))
            }
        }
    }

    /// Registers a mounted Workspace's closing token; pool connections open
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
            .insert(workspace, Arc::new(AtomicBool::new(false)));
        Ok(())
    }

    /// The mount's closing token: false while live, true once the mount is
    /// closing. Read-ahead fetches watch the same token.
    pub fn closing_token(
        &self,
        workspace: WorkspaceId,
    ) -> Result<Arc<AtomicBool>, ReadAdmissionError> {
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

    pub fn borrow(
        self: &Arc<Self>,
        closing: &Arc<AtomicBool>,
    ) -> Result<ReaderLease, Arc<PortError>> {
        let mut prefill_deadline: Option<Instant> = None;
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
            if closing.load(Ordering::Acquire) {
                return Err(Arc::new(PortError::ReadAdmission(
                    ReadAdmissionError::NoReaders,
                )));
            }
            if state.idle.is_empty() && state.prefilling && state.prefill_waiters == 0 {
                // One demand joins the in-flight post-readiness prefill under a
                // single deadline across wakeups; concurrent extra demands open
                // reader #2 without head-of-line delay.
                let now = Instant::now();
                let deadline = *prefill_deadline.get_or_insert(now + PREFILL_WAIT_LIMIT);
                if let Some(remaining) = deadline
                    .checked_duration_since(now)
                    .filter(|d| !d.is_zero())
                {
                    state.prefill_waiters += 1;
                    let mut wait_guard = PrefillWaitGuard {
                        state: &self.state,
                        active: true,
                    };
                    let wait_start = Instant::now();
                    let (mut next_state, _) = self
                        .ready
                        .wait_timeout(state, remaining)
                        .map_err(|_| Arc::new(PortError::Poisoned))?;
                    next_state.prefill_waiters = next_state.prefill_waiters.saturating_sub(1);
                    wait_guard.active = false;
                    drop(next_state);
                    let elapsed = wait_start.elapsed();
                    layerfs_telemetry::timer::waits::add(
                        layerfs_telemetry::timer::waits::Wait::ReadSession,
                        elapsed,
                    );
                    self.pool_wait_ns.fetch_add(
                        elapsed.as_nanos().min(u64::MAX as u128) as u64,
                        Ordering::Relaxed,
                    );
                    continue;
                }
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
                if closing.load(Ordering::Acquire) {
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
                state.lent_owner.insert(candidate.index, closing.clone());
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
                    prefill: false,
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
                        if closing.load(Ordering::Acquire) {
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
                        state.lent_owner.insert(index, closing.clone());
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
        let session = Arc::new(ReadSession::with_closing(
            0,
            reader,
            self.counts.clone(),
            self.control_closing.clone(),
        ));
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

    /// The control reader, if it is open: this opens none.
    pub fn open_control(&self) -> Option<Arc<ReadSession>> {
        self.state.lock().ok()?.control.clone()
    }

    /// The control reader's closing flag; read-ahead fetches behind Store-level
    /// operations watch it, even before the control reader opens.
    pub fn control_closing(&self) -> Arc<AtomicBool> {
        self.control_closing.clone()
    }

    /// Sets the Workspace's closing token while its owner is being closed.
    /// The close still removes the token and trims idle readers.
    pub fn start_close(&self, workspace: WorkspaceId) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(closing) = state.mounted.get(&workspace) {
            closing.store(true, Ordering::Release);
        }
    }

    /// Sets the Workspace's closing token and ends the demands it borrowed: a
    /// reader with a stop (PostgreSQL) is waited for up to its close grace and
    /// then stopped, while one without a stop (SQLite) is waited for until its
    /// demand returns. No other Workspace's reader is stopped. Idle readers are
    /// trimmed to `POOL_MIN` when this was the last mount.
    pub fn close(self: &Arc<Self>, workspace: WorkspaceId) -> Result<(), Arc<PortError>> {
        let (to_close, to_stop) = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| Arc::new(PortError::Poisoned))?;
            let token = state.mounted.remove(&workspace);
            let mut to_stop = Vec::new();
            if let Some(closing) = &token {
                closing.store(true, Ordering::Release);
                for (index, owner) in &state.lent_owner {
                    if Arc::ptr_eq(owner, closing) {
                        if let Some(session) = state.lent.get(index) {
                            session.start_close();
                            to_stop.push(session.clone());
                        }
                    }
                }
            }
            let to_close = if state.mounted.is_empty() && state.idle.len() > POOL_MIN {
                let excess = state.idle.len() - POOL_MIN;
                let removed: Vec<_> = state.idle.drain(..excess).collect();
                state.closing += removed.len();
                removed
            } else {
                Vec::new()
            };
            (to_close, to_stop)
        };
        if !to_close.is_empty() {
            close_sessions_outside_lock(self, to_close);
        }
        stop_demands(to_stop);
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
                        + state.opening
                        + state.closing,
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

    /// Stops the pool: no later demand borrows, idle and control readers
    /// close, and every lent reader is marked closing and closed the same way:
    /// a reader with a stop ends after the close grace, while one without a
    /// stop is waited for until its demand returns.
    pub fn stop(self: &Arc<Self>) {
        let (to_close, control_to_close, to_stop) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if state.stopping {
                return;
            }
            state.stopping = true;
            self.control_closing.store(true, Ordering::Release);
            for (_, closing) in std::mem::take(&mut state.mounted) {
                closing.store(true, Ordering::Release);
            }
            for session in state.lent.values() {
                session.start_close();
            }
            let to_stop: Vec<_> = state.lent.values().cloned().collect();
            let to_close: Vec<_> = state.idle.drain(..).collect();
            state.closing += to_close.len();
            let control_to_close = state.control.take();
            self.ready.notify_all();
            (to_close, control_to_close, to_stop)
        };
        close_sessions_outside_lock(self, to_close);
        if let Some(control) = control_to_close {
            let _ = control.close();
            if control.failure().is_some() {
                control.discard_connection();
            }
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if control.failure().is_some() {
                state.remember_quarantined(control);
            } else {
                state.retire(&control);
            }
            self.ready.notify_all();
        }
        stop_demands(to_stop);
    }
}
