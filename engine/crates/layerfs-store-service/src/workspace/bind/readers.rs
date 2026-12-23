//! Readers opened at mount, with no shared admission queue or request quota.
use layerfs_history::WorkspaceId;
use layerfs_storage::{StorageError, StoragePolicy, StorageResult};
use std::{
    collections::BTreeMap,
    fmt,
    sync::{atomic::Ordering, Arc, Mutex},
};
use {
    super::reader::{ReadSession, TryAttempt},
    crate::store::{handle::Counts, PortError, StoreReader},
};

pub type ReaderFactory = Arc<dyn Fn(usize) -> StorageResult<StoreReader> + Send + Sync>;
/// Readers of closed SDK private Workspaces kept for the next one (#352
/// F-025 fix 4): an SDK file call binds a private Workspace per call, and
/// opening its reader (a read-only SQLite connection and Storage) was a fixed
/// cost. On SQLite a mounted Workspace's reader still opens at mount and
/// closes at unmount; a Store opened with shared readers (PostgreSQL, #64)
/// keeps every Workspace's healthy reader here, so a mount after an unmount
/// opens no connection, and one idle reader opens after the daemon reported
/// ready ([`ReadSet::prefill`]), so its first mount opens none either. At
/// most this many stay idle: with the writer, its lane connection, the
/// control reader and one per mounted Workspace, they bound a daemon's
/// PostgreSQL connections.
pub const IDLE_READERS: usize = 4;
const MIN_WORKSPACE_READERS: usize = 4;
const MAX_WORKSPACE_READERS_CAP: usize = 8;

fn max_aux() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(MIN_WORKSPACE_READERS)
        .clamp(MIN_WORKSPACE_READERS, MAX_WORKSPACE_READERS_CAP)
        .saturating_sub(1)
}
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
    pub quarantined: usize,
    pub opening_failures: usize,
    pub requests: u64,
    pub lock_wait_ns: u64,
}
struct AuxReaders {
    sessions: Vec<Arc<ReadSession>>,
    opening: usize,
    next_pick: usize,
    closing: bool,
}
impl AuxReaders {
    fn new() -> Self {
        Self {
            sessions: Vec::new(),
            opening: 0,
            next_pick: 0,
            closing: false,
        }
    }
    fn healthy(&self) -> Vec<Arc<ReadSession>> {
        let mut out = self
            .sessions
            .iter()
            .filter(|session| !session.quarantined())
            .cloned()
            .collect::<Vec<_>>();
        if !out.is_empty() {
            let start = self.next_pick % out.len();
            out.rotate_left(start);
        }
        out
    }
}
struct OpeningGuard<'a> {
    readers: &'a ReadSet,
    workspace: WorkspaceId,
    gen: u64,
    armed: bool,
}
impl Drop for OpeningGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut state = self
            .readers
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(aux) = state.aux.get_mut(&(self.workspace, self.gen)) {
            aux.opening = aux.opening.saturating_sub(1);
            if aux.sessions.is_empty() && aux.opening == 0 {
                state.aux.remove(&(self.workspace, self.gen));
            }
        }
    }
}
enum AuxPlan {
    BlockPrimary,
    TryExisting {
        gen: u64,
        sessions: Vec<Arc<ReadSession>>,
    },
}
enum AuxClaim<'a> {
    Block(Arc<ReadSession>),
    TryMore(Vec<Arc<ReadSession>>),
    Open {
        index: usize,
        guard: OpeningGuard<'a>,
    },
}
struct State {
    sessions: BTreeMap<Option<WorkspaceId>, Option<Arc<ReadSession>>>,
    aux: BTreeMap<(WorkspaceId, u64), AuxReaders>,
    generations: BTreeMap<WorkspaceId, u64>,
    next: usize,
    next_generation: u64,
    stopping: bool,
    retired_requests: u64,
    retired_wait_ns: u64,
    opening_failures: BTreeMap<WorkspaceId, (usize, Arc<PortError>)>,
    /// Readers that served a closed Workspace without failure, with the
    /// identity each was opened under; reads take a fresh transaction each
    /// call, so a kept reader carries no Workspace state.
    idle: Vec<(usize, StoreReader)>,
    /// Workspaces whose reader goes back to `idle` at close.
    pooled: std::collections::BTreeSet<WorkspaceId>,
}
pub(crate) struct ReadSet {
    state: Mutex<State>,
    factory: ReaderFactory,
    counts: Arc<Counts>,
    capacity: usize,
    max_aux: usize,
    policy: StoragePolicy,
    /// Every Workspace takes and returns idle readers, not only pooled ones.
    shared: bool,
    /// Serializes the one open of a control reader not opened at start.
    opening_control: Mutex<()>,
    /// The one idle reader opened after readiness was claimed (#64).
    prefill_claimed: std::sync::atomic::AtomicBool,
}
impl ReadSet {
    /// `control`, when given, is the control reader opened at start; without
    /// one, it opens at its first use ([`Self::control`]). `shared` makes
    /// every Workspace's reader come from and return to the idle readers.
    pub fn new(
        control: Option<StoreReader>,
        factory: ReaderFactory,
        counts: Arc<Counts>,
        (capacity, policy, shared): (usize, StoragePolicy, bool),
    ) -> Arc<Self> {
        let control = control.map(|control| Arc::new(ReadSession::new(0, control, counts.clone())));
        Arc::new(Self {
            state: Mutex::new(State {
                sessions: BTreeMap::from_iter(control.map(|control| (None, Some(control)))),
                aux: BTreeMap::new(),
                generations: BTreeMap::new(),
                next: 1,
                next_generation: 1,
                stopping: false,
                retired_requests: 0,
                retired_wait_ns: 0,
                opening_failures: BTreeMap::new(),
                idle: Vec::new(),
                pooled: Default::default(),
            }),
            factory,
            counts,
            capacity,
            max_aux: max_aux(),
            policy,
            shared,
            opening_control: Mutex::new(()),
            prefill_claimed: std::sync::atomic::AtomicBool::new(false),
        })
    }
    /// Opens one idle reader ahead of the first mount (#64, owner decision
    /// 2026-11-06: one eager reader, opened after the daemon reported
    /// ready, never before). Only shared readers (PostgreSQL) are kept
    /// idle; `None` without them, on any call after the first, and when an
    /// idle reader is already there. It is one attempt: a failure is
    /// counted and returned to the caller to record, nothing is kept and
    /// nothing opens it again; the first mount then opens its own reader.
    /// The reader joins the idle readers under their cap
    /// ([`IDLE_READERS`]); a mount that comes first opens its own.
    pub fn prefill(&self) -> Option<StorageResult<()>> {
        if !self.shared || self.prefill_claimed.swap(true, Ordering::SeqCst) {
            return None;
        }
        let index = {
            let mut state = match self.state.lock() {
                Ok(state) => state,
                Err(_) => return Some(Err(StorageError::Integrity("reader set poisoned"))),
            };
            if state.stopping || !state.idle.is_empty() {
                return None;
            }
            let index = state.next;
            match index.checked_add(1) {
                Some(next) => state.next = next,
                None => return Some(Err(StorageError::Integrity("reader identity exhausted"))),
            }
            index
        };
        let opened =
            (self.factory)(index).and_then(|reader| match reader.storage.policy() == self.policy {
                true => Ok(reader),
                false => Err(StorageError::Integrity("idle reader policy")),
            });
        let reader = match opened {
            Ok(reader) => reader,
            Err(error) => {
                self.counts.prefill_failures.fetch_add(1, Ordering::Relaxed);
                return Some(Err(error));
            }
        };
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(_) => return Some(Err(StorageError::Integrity("reader set poisoned"))),
        };
        // a reader the set cannot keep closes with its drop
        if !state.stopping && state.idle.len() < IDLE_READERS {
            state.idle.push((index, reader));
            self.counts
                .readers_prefilled
                .fetch_add(1, Ordering::Relaxed);
        }
        Some(Ok(()))
    }
    /// Opens `workspace`'s reader; a `pooled` (SDK private) Workspace takes
    /// an idle one first and gives it back at close.
    pub fn mount(&self, workspace: WorkspaceId, pooled: bool) -> Result<(), Arc<PortError>> {
        let candidate = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| Arc::new(PortError::Poisoned))?;
            // An identity whose reader opening had an unknown outcome never
            // opens again; its failed mount gave its slot back (#1250).
            if state.stopping
                || state.sessions.contains_key(&Some(workspace))
                || state.opening_failures.contains_key(&workspace)
            {
                return Err(Arc::new(PortError::ReadAdmission(
                    ReadAdmissionError::Stopped,
                )));
            }
            if state.sessions.keys().flatten().count() >= self.capacity {
                return Err(Arc::new(PortError::ReadAdmission(
                    ReadAdmissionError::Capacity,
                )));
            }
            state.sessions.insert(Some(workspace), None);
            match pooled || self.shared {
                true => {
                    state.pooled.insert(workspace);
                    state.idle.pop()
                }
                false => None,
            }
        };
        // An idle reader is checked outside the lock (a PostgreSQL one
        // locally, and with one round trip once its connection has been
        // silent 30 s, #64/#768); one that cannot serve is dropped, never
        // handed to this Workspace, and a new reader opens instead.
        let (index, result) = match candidate.filter(|(_, reader)| reader.usable()) {
            Some((index, reader)) => {
                self.counts.readers_reused.fetch_add(1, Ordering::Relaxed);
                let session = ReadSession::new(index, reader, self.counts.clone());
                (index, Ok(Arc::new(session)))
            }
            None => {
                let index = {
                    let mut state = self
                        .state
                        .lock()
                        .map_err(|_| Arc::new(PortError::Poisoned))?;
                    let index = state.next;
                    match index.checked_add(1) {
                        Some(next) => state.next = next,
                        None => {
                            state.sessions.remove(&Some(workspace));
                            return Err(Arc::new(PortError::Storage(StorageError::Integrity(
                                "reader identity exhausted",
                            ))));
                        }
                    }
                    index
                };
                self.counts.readers_opened.fetch_add(1, Ordering::Relaxed);
                let result = (self.factory)(index).and_then(|reader| {
                    if reader.storage.policy() != self.policy {
                        return Err(StorageError::Integrity("Workspace reader policy"));
                    }
                    Ok(Arc::new(ReadSession::new(
                        index,
                        reader,
                        self.counts.clone(),
                    )))
                });
                (index, result)
            }
        };
        let mut state = self
            .state
            .lock()
            .map_err(|_| Arc::new(PortError::Poisoned))?;
        match result {
            Ok(reader) => {
                if state.stopping {
                    reader.close()?;
                    state.sessions.remove(&Some(workspace));
                    return Err(Arc::new(PortError::ReadAdmission(
                        ReadAdmissionError::Stopped,
                    )));
                }
                let generation = state.next_generation;
                let Some(next_generation) = generation.checked_add(1) else {
                    drop(state);
                    let _ = reader.close();
                    let mut state = self
                        .state
                        .lock()
                        .map_err(|_| Arc::new(PortError::Poisoned))?;
                    state.sessions.remove(&Some(workspace));
                    state.pooled.remove(&workspace);
                    return Err(Arc::new(PortError::Storage(StorageError::Integrity(
                        "reader generation exhausted",
                    ))));
                };
                state.next_generation = next_generation;
                state.sessions.insert(Some(workspace), Some(reader));
                state.generations.insert(workspace, generation);
                Ok(())
            }
            Err(error) => {
                // Unknown opening never authorizes a new open for this
                // identity: it stays recorded, reported by `failures` and
                // refused above. The slot goes back either way: a refused
                // bind never closes its reader, so keeping the slot took one
                // mount away for the daemon's life (#1250).
                let unknown = error.is_unknown_outcome();
                let error = Arc::new(PortError::Storage(error));
                if unknown {
                    state
                        .opening_failures
                        .insert(workspace, (index, error.clone()));
                }
                state.sessions.remove(&Some(workspace));
                state.pooled.remove(&workspace);
                Err(error)
            }
        }
    }
    pub fn admit(&self) -> Result<(), ReadAdmissionError> {
        let state = self
            .state
            .lock()
            .map_err(|_| ReadAdmissionError::Poisoned)?;
        if state.stopping {
            Err(ReadAdmissionError::Stopped)
        } else {
            Ok(())
        }
    }
    /// The control reader (session 0), opened here at its first use when
    /// the Store did not open it at start (#64). That open is the calling
    /// operation's one attempt: its failure is that operation's, nothing is
    /// kept, and a later operation opens it again. A read-only open changes
    /// nothing on the server, so an unknown outcome leaves no custody.
    pub fn control(&self) -> Result<Arc<ReadSession>, Arc<PortError>> {
        let admission = |error| Arc::new(PortError::ReadAdmission(error));
        match self.session(None) {
            Err(ReadAdmissionError::NoReaders) => {}
            other => return other.map_err(admission),
        }
        let _opening = self
            .opening_control
            .lock()
            .map_err(|_| Arc::new(PortError::Poisoned))?;
        match self.session(None) {
            Err(ReadAdmissionError::NoReaders) => {}
            other => return other.map_err(admission),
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
        state.sessions.insert(None, Some(session.clone()));
        Ok(session)
    }
    pub fn session(
        &self,
        workspace: Option<WorkspaceId>,
    ) -> Result<Arc<ReadSession>, ReadAdmissionError> {
        let state = self
            .state
            .lock()
            .map_err(|_| ReadAdmissionError::Poisoned)?;
        if state.stopping {
            return Err(ReadAdmissionError::Stopped);
        }
        state
            .sessions
            .get(&workspace)
            .and_then(Clone::clone)
            .ok_or(ReadAdmissionError::NoReaders)
    }
    /// Runs one mounted Workspace read, starting non-blockingly on `primary`
    /// and lazily expanding a bounded per-mount SQLite auxiliary session pool
    /// (`max_aux`) only on lock contention.
    pub(crate) fn run_workspace<T>(
        &self,
        workspace: WorkspaceId,
        primary: &Arc<ReadSession>,
        mut call: impl FnMut(&ReadSession, bool) -> TryAttempt<T>,
    ) -> Result<T, Arc<PortError>> {
        if let TryAttempt::Done(result) = call(primary, false) {
            return result;
        }
        let (gen, mut to_try) = match self.snapshot_aux(workspace, primary)? {
            AuxPlan::BlockPrimary => return call(primary, true).into_result(),
            AuxPlan::TryExisting { gen, sessions } => (gen, sessions),
        };
        let mut tried = Vec::with_capacity(self.max_aux);
        loop {
            for session in to_try.drain(..) {
                if let TryAttempt::Done(result) = call(&session, false) {
                    return result;
                }
                tried.push(session);
            }
            match self.reserve_aux_open(workspace, primary, gen, &tried)? {
                AuxClaim::Block(session) => return call(&session, true).into_result(),
                AuxClaim::TryMore(more) => to_try = more,
                AuxClaim::Open { index, guard } => {
                    self.counts.readers_opened.fetch_add(1, Ordering::Relaxed);
                    let opened = (self.factory)(index);
                    match self.finish_aux_open(workspace, primary, gen, index, guard, opened)? {
                        Some(session) => return call(&session, true).into_result(),
                        None => return call(primary, true).into_result(),
                    }
                }
            }
        }
    }
    fn snapshot_aux(
        &self,
        workspace: WorkspaceId,
        primary: &Arc<ReadSession>,
    ) -> Result<AuxPlan, Arc<PortError>> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| Arc::new(PortError::Poisoned))?;
        if state.stopping || self.shared || state.pooled.contains(&workspace) || self.max_aux == 0 {
            return Ok(AuxPlan::BlockPrimary);
        }
        let active_primary = state
            .sessions
            .get(&Some(workspace))
            .and_then(Option::as_ref)
            .is_some_and(|session| Arc::ptr_eq(session, primary));
        let Some(gen) = state.generations.get(&workspace).copied() else {
            return Ok(AuxPlan::BlockPrimary);
        };
        if !active_primary {
            return Ok(AuxPlan::BlockPrimary);
        }
        let sessions = match state.aux.get_mut(&(workspace, gen)) {
            Some(aux) if aux.closing => return Ok(AuxPlan::BlockPrimary),
            Some(aux) => {
                let sessions = aux.healthy();
                if !sessions.is_empty() {
                    aux.next_pick = aux.next_pick.wrapping_add(1);
                }
                sessions
            }
            None => Vec::new(),
        };
        Ok(AuxPlan::TryExisting { gen, sessions })
    }
    fn reserve_aux_open(
        &self,
        workspace: WorkspaceId,
        primary: &Arc<ReadSession>,
        gen: u64,
        tried: &[Arc<ReadSession>],
    ) -> Result<AuxClaim<'_>, Arc<PortError>> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| Arc::new(PortError::Poisoned))?;
        let valid_mount = !state.stopping
            && state.generations.get(&workspace).copied() == Some(gen)
            && state
                .sessions
                .get(&Some(workspace))
                .and_then(Option::as_ref)
                .is_some_and(|session| Arc::ptr_eq(session, primary));
        if !valid_mount {
            return Ok(AuxClaim::Block(primary.clone()));
        }
        if state
            .aux
            .get(&(workspace, gen))
            .is_some_and(|aux| aux.closing)
        {
            return Ok(AuxClaim::Block(primary.clone()));
        }
        if let Some(aux) = state.aux.get_mut(&(workspace, gen)) {
            let unseen = aux
                .healthy()
                .into_iter()
                .filter(|s| !tried.iter().any(|seen| Arc::ptr_eq(seen, s)))
                .collect::<Vec<_>>();
            if !unseen.is_empty() {
                aux.next_pick = aux.next_pick.wrapping_add(1);
                return Ok(AuxClaim::TryMore(unseen));
            }
        }
        let any_quarantined = primary.quarantined()
            || state.opening_failures.contains_key(&workspace)
            || state
                .aux
                .get(&(workspace, gen))
                .is_some_and(|aux| aux.sessions.iter().any(|s| s.quarantined()));
        let in_flight = state
            .aux
            .get(&(workspace, gen))
            .map_or(0, |aux| aux.sessions.len() + aux.opening);
        if any_quarantined || in_flight >= self.max_aux {
            return Ok(AuxClaim::Block(
                self.pick_round_robin(&mut state, workspace, gen, primary),
            ));
        }
        let index = state.next;
        let next = index.checked_add(1).ok_or_else(|| {
            Arc::new(PortError::Storage(StorageError::Integrity(
                "reader identity exhausted",
            )))
        })?;
        state.next = next;
        let aux = state
            .aux
            .entry((workspace, gen))
            .or_insert_with(AuxReaders::new);
        aux.opening += 1;
        Ok(AuxClaim::Open {
            index,
            guard: OpeningGuard {
                readers: self,
                workspace,
                gen,
                armed: true,
            },
        })
    }
    fn pick_round_robin(
        &self,
        state: &mut State,
        workspace: WorkspaceId,
        gen: u64,
        primary: &Arc<ReadSession>,
    ) -> Arc<ReadSession> {
        let Some(aux) = state.aux.get_mut(&(workspace, gen)) else {
            return primary.clone();
        };
        let mut pool = Vec::with_capacity(1 + aux.sessions.len());
        if !primary.quarantined() {
            pool.push(primary.clone());
        }
        pool.extend(aux.sessions.iter().filter(|s| !s.quarantined()).cloned());
        if pool.is_empty() {
            return primary.clone();
        }
        let pick = aux.next_pick % pool.len();
        aux.next_pick = aux.next_pick.wrapping_add(1);
        pool.swap_remove(pick)
    }
    fn finish_aux_open(
        &self,
        workspace: WorkspaceId,
        primary: &Arc<ReadSession>,
        gen: u64,
        index: usize,
        mut guard: OpeningGuard<'_>,
        opened: StorageResult<StoreReader>,
    ) -> Result<Option<Arc<ReadSession>>, Arc<PortError>> {
        let session =
            match opened {
                Ok(reader) if reader.storage.policy() == self.policy => Ok(Arc::new(
                    ReadSession::new(index, reader, self.counts.clone()),
                )),
                Ok(_reader) => Err(StorageError::Integrity("auxiliary Workspace reader policy")),
                Err(error) => Err(error),
            };
        let mut state = self
            .state
            .lock()
            .map_err(|_| Arc::new(PortError::Poisoned))?;
        let mut closing = false;
        if let Some(aux) = state.aux.get_mut(&(workspace, gen)) {
            aux.opening = aux.opening.saturating_sub(1);
            closing = aux.closing;
        }
        guard.armed = false;
        let valid_mount = !state.stopping
            && !closing
            && state.generations.get(&workspace).copied() == Some(gen)
            && state
                .sessions
                .get(&Some(workspace))
                .and_then(Option::as_ref)
                .is_some_and(|session| Arc::ptr_eq(session, primary));
        match session {
            Ok(session) => {
                let any_quarantined = primary.quarantined()
                    || state.opening_failures.contains_key(&workspace)
                    || state
                        .aux
                        .get(&(workspace, gen))
                        .is_some_and(|aux| aux.sessions.iter().any(|s| s.quarantined()));
                if valid_mount && !any_quarantined {
                    if let Some(aux) = state.aux.get_mut(&(workspace, gen)) {
                        aux.sessions.push(session.clone());
                        return Ok(Some(session));
                    }
                }
                if let Some(aux) = state.aux.get(&(workspace, gen)) {
                    if aux.sessions.is_empty() && aux.opening == 0 {
                        state.aux.remove(&(workspace, gen));
                    }
                }
                drop(state);
                let _ = session.close();
                Ok(None)
            }
            Err(error) => {
                let unknown = error.is_unknown_outcome();
                let error = Arc::new(PortError::Storage(error));
                if unknown && valid_mount {
                    state
                        .opening_failures
                        .entry(workspace)
                        .or_insert((index, error.clone()));
                }
                if let Some(aux) = state.aux.get(&(workspace, gen)) {
                    if aux.sessions.is_empty() && aux.opening == 0 {
                        state.aux.remove(&(workspace, gen));
                    }
                }
                Err(error)
            }
        }
    }
    pub fn close(&self, workspace: WorkspaceId) -> Result<(), Arc<PortError>> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| Arc::new(PortError::Poisoned))?;
        let pooled = state.pooled.remove(&workspace);
        let gen = state.generations.get(&workspace).copied();
        if let Some(gen) = gen {
            if let Some(aux) = state.aux.get_mut(&(workspace, gen)) {
                aux.closing = true;
            }
        }
        let primary = state.sessions.get(&Some(workspace)).and_then(Clone::clone);
        let aux_sessions = gen
            .and_then(|gen| state.aux.get(&(workspace, gen)))
            .map(|aux| aux.sessions.clone())
            .unwrap_or_default();
        let mut first_error = None;
        let mut primary_released = false;
        if let Some(session) = primary {
            match session.release() {
                Ok(reader) => {
                    primary_released = true;
                    state.retired_requests = state
                        .retired_requests
                        .saturating_add(session.requests.load(Ordering::Relaxed));
                    state.retired_wait_ns = state
                        .retired_wait_ns
                        .saturating_add(session.wait_ns.load(Ordering::Relaxed));
                    if let Some(reader) = reader.filter(|_| pooled) {
                        if !state.stopping && state.idle.len() < IDLE_READERS {
                            state.idle.push((session.index, reader));
                        }
                    }
                }
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        for session in aux_sessions {
            match session.release() {
                Ok(_reader) => {
                    state.retired_requests = state
                        .retired_requests
                        .saturating_add(session.requests.load(Ordering::Relaxed));
                    state.retired_wait_ns = state
                        .retired_wait_ns
                        .saturating_add(session.wait_ns.load(Ordering::Relaxed));
                }
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        if let Some(gen) = gen {
            if let Some(aux) = state.aux.get_mut(&(workspace, gen)) {
                aux.sessions.retain(|session| session.failure().is_some());
                if aux.sessions.is_empty() && aux.opening == 0 {
                    state.aux.remove(&(workspace, gen));
                }
            }
        }
        if let Some(error) = first_error {
            if primary_released {
                if let Some(slot) = state.sessions.get_mut(&Some(workspace)) {
                    *slot = None;
                }
            }
            return Err(error);
        }
        if let Some(cause) = state
            .opening_failures
            .get(&workspace)
            .map(|(_, cause)| cause.clone())
        {
            if primary_released {
                if let Some(slot) = state.sessions.get_mut(&Some(workspace)) {
                    *slot = None;
                }
            }
            return Err(cause);
        }
        state.sessions.remove(&Some(workspace));
        state.generations.remove(&workspace);
        Ok(())
    }
    fn sessions(&self) -> Vec<Arc<ReadSession>> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state
            .sessions
            .values()
            .flatten()
            .chain(state.aux.values().flat_map(|aux| aux.sessions.iter()))
            .cloned()
            .collect()
    }
    pub fn work(&self) -> ReadServiceWork {
        let (mut work, sessions) = {
            let (state, poisoned) = match self.state.lock() {
                Ok(state) => (state, false),
                Err(poison) => (poison.into_inner(), true),
            };
            (
                ReadServiceWork {
                    stopping: state.stopping || poisoned,
                    poisoned,
                    opening_failures: state.opening_failures.len(),
                    requests: state.retired_requests,
                    lock_wait_ns: state.retired_wait_ns,
                    ..ReadServiceWork::default()
                },
                state
                    .sessions
                    .values()
                    .flatten()
                    .chain(state.aux.values().flat_map(|aux| aux.sessions.iter()))
                    .cloned()
                    .collect::<Vec<_>>(),
            )
        };
        for session in sessions {
            work.readers += 1;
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
        self.sessions()
            .iter()
            .find(|session| session.index == index)?
            .diagnostics()
    }
    pub fn failures(&self) -> Vec<(usize, Arc<PortError>)> {
        let mut failures = self
            .sessions()
            .iter()
            .filter_map(|session| session.failure().map(|error| (session.index, error)))
            .collect::<Vec<_>>();
        failures.extend(
            self.state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .opening_failures
                .values()
                .cloned(),
        );
        failures
    }
    pub fn stop(&self) {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if state.stopping {
                return;
            }
            state.stopping = true;
            state.idle.clear();
        }
        let sessions = self.sessions();
        for session in &sessions {
            let _ = session.close();
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        for session in sessions {
            if session.failure().is_none() {
                state.retired_requests = state
                    .retired_requests
                    .saturating_add(session.requests.load(Ordering::Relaxed));
                state.retired_wait_ns = state
                    .retired_wait_ns
                    .saturating_add(session.wait_ns.load(Ordering::Relaxed));
            }
        }
        state.sessions.retain(|_, session| {
            session
                .as_ref()
                .is_none_or(|session| session.failure().is_some())
        });
        state.aux.retain(|_, aux| {
            aux.closing = true;
            aux.sessions.retain(|session| session.failure().is_some());
            !aux.sessions.is_empty() || aux.opening > 0
        });
        let State {
            ref sessions,
            ref aux,
            ref mut generations,
            ..
        } = *state;
        generations
            .retain(|ws, gen| sessions.contains_key(&Some(*ws)) || aux.contains_key(&(*ws, *gen)));
    }
}
