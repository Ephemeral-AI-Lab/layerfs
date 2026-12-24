//! Calling-thread jobs under one Workspace connection lock.
use super::{
    reclaim::step,
    state::{elapsed, HandBack, Shared},
};
use crate::{JobWork, OwnerWork, ServiceClass};
use layerfs_overlay::{DatabaseProfile, Overlay, OverlayError, ProfileConfig, StatementKind};
use layerfs_vfs::Route;
use std::{
    fmt, io,
    panic::{catch_unwind, AssertUnwindSafe},
    path::Path,
    sync::{atomic::Ordering, Arc, Mutex},
    time::Instant,
};
#[derive(Clone, Copy, Debug)]
pub struct OwnerConfig {
    pub namespaces: usize,
}
impl Default for OwnerConfig {
    fn default() -> Self {
        Self { namespaces: 16 }
    }
}
#[derive(Debug)]
pub enum OwnerError {
    Io(io::Error),
    /// Failed unlink keeps the original file identity handle, not just its path.
    Deletion {
        cause: io::Error,
        backing: std::fs::File,
    },
    Overlay(OverlayError),
    Stopped,
    Retained(Arc<OwnerError>),
    /// The retained maintenance failure, refusing a capture whose fold-back
    /// can no longer run.
    MaintenanceStopped(Arc<OverlayError>),
    Attempted(Box<WorkspaceCallFailure>),
    AdmissionFull,
    InvalidAdmission,
    IdentityExhausted,
    /// Original join payload. The mutex preserves Sync error custody even
    /// when the caller's original panic value is Send but not Sync.
    WorkspacePanicked(WorkspacePanic),
    Unattempted {
        cause: Box<OwnerError>,
        input: OriginalInput,
    },
    Install {
        cause: Box<layerfs_vfs::WorkspaceError>,
        input: Box<layerfs_vfs::PreparedBase>,
    },
    /// Exact failure of an attempted namespace job; never replayed.
    Workspace(Box<layerfs_vfs::WorkspaceError>),
}
/// Original attempted failure and the backing it may still own.
pub struct WorkspaceCallFailure {
    pub cause: Box<OwnerError>,
    pub work: JobWork,
    _backing: Option<Arc<super::roster::backing::Backing>>,
}
impl fmt::Debug for WorkspaceCallFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.cause.fmt(f)
    }
}
pub struct WorkspacePanic {
    pub payload: Mutex<Box<dyn std::any::Any + Send>>,
    // A panic establishes neither rollback nor a checked close. Keep the exact
    // connection and memory state in the failure, with no implicit replay/drop.
    _connection: Mutex<std::mem::ManuallyDrop<Box<Overlay>>>,
}
impl fmt::Debug for WorkspacePanic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Workspace panic and original connection retained")
    }
}
pub struct OriginalInput(Mutex<Box<dyn std::any::Any + Send>>);
impl OriginalInput {
    pub(super) fn new<T: Send + 'static>(input: T) -> Self {
        Self(Mutex::new(Box::new(input)))
    }
    pub fn inspect<T: 'static, R>(&self, inspect: impl FnOnce(Option<&T>) -> R) -> R {
        let input = self.0.lock().unwrap_or_else(|e| e.into_inner());
        inspect(input.downcast_ref())
    }
}
impl fmt::Debug for OriginalInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("original input retained")
    }
}
#[derive(Clone, Copy)]
pub enum Readiness {
    Capture,
    Install(layerfs_overlay::Capture),
}
impl fmt::Display for OwnerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for OwnerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Retained(error) => Some(error.as_ref()),
            Self::MaintenanceStopped(cause) => Some(cause.as_ref()),
            Self::Attempted(error) => Some(error.cause.as_ref()),
            Self::Io(error) => Some(error),
            Self::Deletion { cause, .. } => Some(cause),
            Self::Overlay(error) => Some(error),
            Self::Unattempted { cause, .. } => Some(cause.as_ref()),
            Self::Install { cause, .. } => Some(cause.as_ref()),
            Self::Workspace(cause) => Some(cause.as_ref()),
            _ => None,
        }
    }
}

pub struct Owner {
    pub(super) client: OwnerClient,
    pub(super) profile: DatabaseProfile,
}
#[derive(Clone)]
pub struct OwnerClient {
    pub(super) context: Context,
}
#[derive(Clone)]
pub(super) enum Context {
    Roster(Arc<super::roster::workspaces::Workspaces>),
    Workspace(Arc<Shared>),
}
impl Owner {
    pub fn start(
        path: &Path,
        profile: ProfileConfig,
        config: OwnerConfig,
    ) -> Result<Self, OwnerError> {
        Self::start_observed(path, profile, config).result
    }
    pub fn start_observed(
        path: &Path,
        profile: ProfileConfig,
        config: OwnerConfig,
    ) -> crate::OwnerStart {
        super::roster::workspaces::start(path, profile, config)
    }
    pub(super) fn start_copy(
        path: &Path,
        template: &Path,
        profile: ProfileConfig,
        shared: Arc<Shared>,
    ) -> crate::OwnerStart {
        let started = Instant::now();
        let created = Overlay::copy_template_observed(path, profile, template);
        let startup = Arc::new(created.work);
        let result = created.result.map_err(OwnerError::Overlay).map(|db| {
            let profile = db.profile().clone();
            {
                let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                state.db = Some(Box::new(db));
                state.initial = Some(startup.clone());
            }
            Self {
                client: OwnerClient {
                    context: Context::Workspace(shared),
                },
                profile,
            }
        });
        crate::OwnerStart {
            result,
            startup,
            creation_reported: true,
            elapsed_ns: elapsed(started),
        }
    }
    pub fn configuration(&self) -> OwnerConfig {
        self.client
            .roster()
            .map_or(OwnerConfig { namespaces: 1 }, |pool| pool.configuration())
    }
    pub fn client(&self) -> OwnerClient {
        self.client.clone()
    }
    pub fn profile(&self) -> &DatabaseProfile {
        &self.profile
    }
    /// Dynamic page-cache budget state for this owner's Workspace pool.
    pub fn cache_status(&self) -> Option<super::roster::cache_watcher::CacheBudgetStatus> {
        self.client.cache_status()
    }
    /// Forces a cache rebalance using optional memory override and clock advance.
    pub fn rebalance_cache_with_memory(
        &self,
        memory: Option<layerfs_os::process::MemoryInfo>,
        advance_ms: u64,
    ) -> Option<super::roster::cache_watcher::CacheBudgetStatus> {
        self.client.rebalance_cache_with_memory(memory, advance_ms)
    }
    /// Queries live SQLite `PRAGMA cache_size` for mounted `namespace`.
    pub fn query_overlay_cache_size(&self, namespace: i64) -> Option<i64> {
        self.client.query_overlay_cache_size(namespace)
    }
    pub fn stop(self) -> Result<(), OwnerError> {
        if let Some(pool) = self.client.roster() {
            pool.stop()
        } else {
            self.client.close_connection()
        }
    }
}
impl Drop for Owner {
    fn drop(&mut self) {
        if let Some(pool) = self.client.roster() {
            let _ = pool.stop();
        } else {
            let _ = self.client.close_connection();
        }
    }
}
impl OwnerClient {
    /// Dynamic page-cache budget state for this owner's Workspace pool.
    pub fn cache_status(&self) -> Option<super::roster::cache_watcher::CacheBudgetStatus> {
        self.roster().map(|w| w.cache_status())
    }
    /// Forces a cache rebalance using optional memory override and clock advance.
    pub fn rebalance_cache_with_memory(
        &self,
        memory: Option<layerfs_os::process::MemoryInfo>,
        advance_ms: u64,
    ) -> Option<super::roster::cache_watcher::CacheBudgetStatus> {
        self.roster()
            .map(|w| w.rebalance_cache_with_memory(memory, advance_ms))
    }
    /// Queries live SQLite `PRAGMA cache_size` for mounted `namespace`.
    pub fn query_overlay_cache_size(&self, namespace: i64) -> Option<i64> {
        self.roster()
            .and_then(|w| w.query_overlay_cache_size(namespace))
    }
    pub(super) fn roster(&self) -> Option<&Arc<super::roster::workspaces::Workspaces>> {
        match &self.context {
            Context::Roster(pool) => Some(pool),
            Context::Workspace(_) => None,
        }
    }
    pub(super) fn connection(&self) -> Result<&Arc<Shared>, OwnerError> {
        match &self.context {
            Context::Workspace(shared) => Ok(shared),
            Context::Roster(_) => Err(OwnerError::InvalidAdmission),
        }
    }

    /// One short operation; the closure performs at most one transaction and
    /// does no provider I/O. Before-effect failure retains the original input.
    pub fn call<T, F>(
        &self,
        route: Route,
        class: ServiceClass,
        ready: Option<Readiness>,
        action: F,
    ) -> Result<T, OwnerError>
    where
        F: FnOnce(&Overlay) -> layerfs_overlay::OverlayResult<T> + Send + 'static,
    {
        self.call_observed(Some(route), class, ready, move |db, _| {
            action(db).map_err(OwnerError::Overlay)
        })
        .map(|(value, _)| value)
    }
    pub fn call_observed<T, F>(
        &self,
        route: Option<Route>,
        class: ServiceClass,
        ready: Option<Readiness>,
        action: F,
    ) -> Result<(T, JobWork), OwnerError>
    where
        F: FnOnce(&Overlay, Option<Route>) -> Result<T, OwnerError> + Send + 'static,
    {
        self.job(route, class, ready, true, action)
    }
    /// One short operation, as `call`, that leaves the maintenance it readies
    /// queued without handing it to the reclaim thread; when it wrote, the
    /// thread takes no further step either. The next job of any caller, or
    /// `reclaim`, hands the queue over; terminal close deletes it with the
    /// file. Commit's releases use it so their reclamation follows the reply.
    pub fn call_deferred<T, F>(&self, route: Route, action: F) -> Result<T, OwnerError>
    where
        F: FnOnce(&Overlay) -> layerfs_overlay::OverlayResult<T> + Send + 'static,
    {
        self.job(
            Some(route),
            ServiceClass::General,
            None,
            false,
            move |db, _| action(db).map_err(OwnerError::Overlay),
        )
        .map(|(value, _)| value)
    }
    /// Hands the Workspace's ready maintenance to the roster's reclaim
    /// thread, as the end of a job does, and returns: no step runs on this
    /// thread. A failed step is retained as the maintenance failure; it is
    /// not returned here. While a terminal unmount holds the Workspace
    /// (`hold_maintenance`) no step runs.
    pub fn reclaim(&self, route: Route) -> Result<(), OwnerError> {
        match self.roster() {
            Some(pool) => pool.client(route.namespace())?.reclaim(route),
            None if self.connection()?.route.get() != Some(&route) => {
                Err(OwnerError::Overlay(OverlayError::Stale))
            }
            None => {
                self.connection()?.hand_over();
                Ok(())
            }
        }
    }
    fn job<T, F>(
        &self,
        route: Option<Route>,
        class: ServiceClass,
        ready: Option<Readiness>,
        drain: bool,
        action: F,
    ) -> Result<(T, JobWork), OwnerError>
    where
        F: FnOnce(&Overlay, Option<Route>) -> Result<T, OwnerError> + Send + 'static,
    {
        if let Some(pool) = self.roster() {
            let client = route
                .ok_or(OwnerError::InvalidAdmission)
                .and_then(|route| pool.client(route.namespace()));
            return match client {
                Ok(client) => client.job(route, class, ready, drain, action),
                Err(cause) => Err(OwnerError::Unattempted {
                    cause: Box::new(cause),
                    input: OriginalInput::new(action),
                }),
            };
        }
        let refuse = |cause, action| OwnerError::Unattempted {
            cause: Box::new(cause),
            input: OriginalInput::new(action),
        };
        let shared = match self.connection() {
            Ok(shared) => shared,
            Err(cause) => return Err(refuse(cause, action)),
        };
        if route.is_some_and(|route| shared.route.get() != Some(&route)) {
            return Err(refuse(OwnerError::Overlay(OverlayError::Stale), action));
        }
        let requested = Instant::now();
        let _back = HandBack(shared);
        let locked = shared.foreground(|| shared.state.lock());
        let mut state = match locked {
            Ok(state) => state,
            Err(_) => return Err(refuse(OwnerError::Stopped, action)),
        };
        let mut wait = elapsed(requested);
        // Before readiness: it gives the lock up between steps.
        if drain && class == ServiceClass::Mutation {
            state = match step::make_room(shared, state) {
                Ok(state) => state,
                Err(_) => return Err(refuse(OwnerError::Stopped, action)),
            };
        }
        // A waiting Capture or known install owns a finite frontier: mutations
        // and source acquisitions that arrive later wait behind it here, before
        // any effect, so sustained traffic cannot keep extending what it awaits.
        let mut fronted = false;
        // Readiness checks already recorded as their own jobs; the receipt of
        // the call that ran them reports them with its final job.
        let mut checks = JobWork::default();
        let (sql, allocation, payload, start) = loop {
            let refused = state
                .failure
                .as_ref()
                .map(|cause| OwnerError::Retained(cause.clone()))
                .or_else(|| (state.stopping || state.db.is_none()).then_some(OwnerError::Stopped));
            if let Some(cause) = refused {
                // Refused before any effect: nothing ran, so no job is counted.
                state.front(ready, &mut fronted, false);
                drop(state);
                shared.changed.notify_all();
                return Err(refuse(cause, action));
            }
            if state.behind_frontier(class) {
                shared.hand_back(false);
                let waiting = Instant::now();
                state = shared
                    .changed
                    .wait(state)
                    .unwrap_or_else(|e| e.into_inner());
                wait = wait.saturating_add(elapsed(waiting));
                continue;
            }
            let db = state.db.as_deref().expect("live connection");
            let start = Instant::now();
            let sql = db.diagnostics();
            let allocation = db.allocation_work();
            let payload = db.payload_work();
            let observed_ready = match ready {
                Some(Readiness::Capture) => {
                    // Composition does not fence later mutations.
                    db.capture_ready().and_then(|ready| {
                        Ok(if ready {
                            Ok(())
                        } else {
                            Err(db.state()?.consolidating.is_none())
                        })
                    })
                }
                Some(Readiness::Install(capture)) => {
                    db.install_ready(capture)
                        .map(|ready| if ready { Ok(()) } else { Err(true) })
                }
                None => Ok(Ok(())),
            };
            if matches!(observed_ready, Ok(Ok(()))) {
                state.front(ready, &mut fronted, false);
                break (sql, allocation, payload, start);
            }
            let mut work = JobWork {
                jobs: 1,
                ..JobWork::default()
            };
            work.sql.accumulate(db.diagnostics().since(&sql));
            work.allocation = db.allocation_work().since(allocation);
            work.payload = db.payload_work().since(payload);
            work.lock_wait_ns = wait;
            work.hold_ns = elapsed(start);
            state.record(class, &work, false);
            checks.jobs += 1;
            checks.sql.accumulate(work.sql);
            checks.allocation.accumulate(work.allocation);
            checks.payload.accumulate(work.payload);
            checks.lock_wait_ns = checks.lock_wait_ns.saturating_add(work.lock_wait_ns);
            checks.hold_ns = checks.hold_ns.saturating_add(work.hold_ns);
            let frontier = matches!(observed_ready, Ok(Err(true)));
            let refused = match observed_ready {
                // A capture behind a fold-back: only a step ends that wait,
                // and no step runs after a failed one.
                Ok(Err(false)) => state
                    .maintenance_error
                    .clone()
                    .map(OwnerError::MaintenanceStopped),
                Ok(_) => None,
                Err(cause) => Some(OwnerError::Overlay(cause)),
            };
            if let Some(cause) = refused {
                state.front(ready, &mut fronted, false);
                drop(state);
                shared.changed.notify_all();
                return Err(refuse(cause, action));
            }
            if state.front(ready, &mut fronted, frontier) {
                shared.changed.notify_all();
            }
            // What this job waits for may be the queued maintenance itself (a
            // failed capture folding back): the reclaim thread runs it.
            if state
                .db
                .as_deref()
                .is_some_and(Overlay::maintenance_pending)
            {
                shared.hand_over();
            }
            let waiting = Instant::now();
            state = shared
                .changed
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
            wait = elapsed(waiting);
        };
        let db = state.db.as_deref().expect("open connection");
        shared.cache.prepare_job(shared, db, class);
        let performed = catch_unwind(AssertUnwindSafe(|| action(db, route)));
        let mut work = JobWork {
            jobs: 1,
            ..JobWork::default()
        };
        work.sql.accumulate(db.diagnostics().since(&sql));
        work.allocation = db.allocation_work().since(allocation);
        work.payload = db.payload_work().since(payload);
        work.lock_wait_ns = wait;
        work.hold_ns = elapsed(start);
        shared.cache.finish_job(shared, db);
        // A quarantined engine can run no later maintenance step: that stop
        // is retained here, with no statement and no job.
        let quarantined = db.quarantined();
        let needs_maintenance = !quarantined && db.maintenance_pending();
        let disposals = db.take_open_disposals();
        if quarantined && state.maintenance_error.is_none() {
            state.maintenance_error = Some(Arc::new(OverlayError::Quarantined));
        }
        if let Some(initial) = state.initial.take() {
            work.sql.accumulate(initial.sql);
            work.allocation.accumulate(initial.allocation);
        }
        let result = match performed {
            Ok(result) => result,
            Err(panic) => {
                let cause = retain_panic(&mut state, panic);
                Err(OwnerError::Retained(cause))
            }
        };
        state.record(class, &work, false);
        work.jobs += checks.jobs;
        work.sql.accumulate(checks.sql);
        work.allocation.accumulate(checks.allocation);
        work.payload.accumulate(checks.payload);
        work.lock_wait_ns = work.lock_wait_ns.saturating_add(checks.lock_wait_ns);
        work.hold_ns = work.hold_ns.saturating_add(checks.hold_ns);
        // A deferred job that wrote keeps what it readied off the reclaim
        // thread too, so a Commit's own reclamation follows its answer; any
        // other job ends that. Both are stored under the lock, before the
        // thread can take its next step.
        if drain {
            shared.deferred.store(false, Ordering::Release);
        } else if work.sql.statements[StatementKind::Begin as usize].executions != 0 {
            shared.deferred.store(true, Ordering::Release);
        }
        // A mutation is charged against the queue it leaves behind, and helps
        // with it only once the reclaim thread has fallen far behind.
        let behind = drain
            && class == ServiceClass::Mutation
            && step::charge(shared, &mut state, work.payload.write_input_bytes);
        let backing = state.backing.clone();
        drop(state);
        shared.changed.notify_all();
        drop(disposals);
        shared.hand_back(needs_maintenance && drain);
        if behind {
            step::assist(shared);
        }
        match result {
            Ok(value) => Ok((value, work)),
            Err(cause) => Err(OwnerError::Attempted(Box::new(WorkspaceCallFailure {
                cause: Box::new(cause),
                work,
                _backing: backing,
            }))),
        }
    }
    fn close_connection(&self) -> Result<(), OwnerError> {
        let shared = self.connection()?;
        let result = self.close_held(shared);
        // With the connection gone (or retained by a failure) the reclaim
        // thread drops its references before this returns.
        shared.reclaimer.forget(shared);
        result
    }
    fn close_held(&self, shared: &Arc<Shared>) -> Result<(), OwnerError> {
        let requested = Instant::now();
        let mut state = shared.state.lock().map_err(|_| OwnerError::Stopped)?;
        let wait = elapsed(requested);
        let start = Instant::now();
        let result = if let Some(cause) = &state.failure {
            Err(OwnerError::Retained(cause.clone()))
        } else {
            state.stopping = true;
            match state.db.take() {
                Some(db) => match db.close_database() {
                    Ok(()) => {
                        if let Some(backing) = &state.backing {
                            backing.closed();
                        }
                        Ok(())
                    }
                    Err(cause) => {
                        let cause = Arc::new(OwnerError::Overlay(cause));
                        state.failure = Some(cause.clone());
                        Err(OwnerError::Retained(cause))
                    }
                },
                None => Ok(()),
            }
        };
        let work = JobWork {
            jobs: 1,
            lock_wait_ns: wait,
            hold_ns: elapsed(start),
            ..JobWork::default()
        };
        state.record(ServiceClass::General, &work, false);
        drop(state);
        shared.changed.notify_all();
        result
    }
    pub fn bound_route(&self) -> Result<Route, OwnerError> {
        self.connection()?
            .route
            .get()
            .copied()
            .ok_or(OwnerError::InvalidAdmission)
    }
    pub fn workspace_client(&self, route: Route) -> Result<Self, OwnerError> {
        match self.roster() {
            Some(pool) => pool.client(route.namespace()),
            None => Ok(self.clone()),
        }
    }
    pub fn retire_namespace(&self, namespace: i64) -> Result<(), OwnerError> {
        self.roster()
            .ok_or(OwnerError::InvalidAdmission)?
            .retire(namespace)
    }
    /// One short hold of the Workspace lock with no SQL: the reply ticket
    /// validates engine, incarnation, generation and revision, and the release
    /// wakes a waiter. Counted as a reply attempt, never as a job of a class.
    /// Queued maintenance is handed to the reclaim thread, never run here.
    pub fn reply_attempted(
        &self,
        publication: layerfs_overlay::Publication,
    ) -> Result<(), OwnerError> {
        let shared = self.connection()?;
        let _back = HandBack(shared);
        let mut state = shared
            .foreground(|| shared.state.lock())
            .map_err(|_| OwnerError::Stopped)?;
        let start = Instant::now();
        if let Some(cause) = &state.failure {
            return Err(OwnerError::Retained(cause.clone()));
        }
        let Some(db) = state.db.as_deref().filter(|_| !state.stopping) else {
            return Err(OwnerError::Stopped);
        };
        let result = db
            .reply_tickets()
            .attempted(publication)
            .map(|_| ())
            .map_err(OwnerError::Overlay);
        let needs_maintenance = db.maintenance_pending();
        let disposals = db.take_open_disposals();
        shared.cache.release_pending(db);
        shared.deferred.store(false, Ordering::Release);
        state.work.reply_attempts = state.work.reply_attempts.saturating_add(1);
        state.work.reply_hold_ns = state.work.reply_hold_ns.saturating_add(elapsed(start));
        let backing = state.backing.clone();
        drop(state);
        shared.changed.notify_all();
        drop(disposals);
        shared.hand_back(needs_maintenance);
        result.map_err(|cause| {
            OwnerError::Attempted(Box::new(WorkspaceCallFailure {
                cause: Box::new(cause),
                work: JobWork::default(),
                _backing: backing,
            }))
        })
    }
    pub fn diagnostics(&self) -> Result<OwnerWork, OwnerError> {
        match self.roster() {
            Some(pool) => pool.diagnostics(),
            None => {
                let mut state = self
                    .connection()?
                    .state
                    .lock()
                    .map_err(|_| OwnerError::Stopped)?;
                state.work.observations = state.work.observations.saturating_add(1);
                Ok(state.work)
            }
        }
    }
    pub fn maintenance_failure(&self) -> Result<Option<Arc<OverlayError>>, OwnerError> {
        if let Some(pool) = self.roster() {
            return pool.maintenance_failure();
        }
        let mut state = self
            .connection()?
            .state
            .lock()
            .map_err(|_| OwnerError::Stopped)?;
        state.work.observations = state.work.observations.saturating_add(1);
        match &state.failure {
            Some(cause) => Err(OwnerError::Retained(cause.clone())),
            None => Ok(state.maintenance_error.clone()),
        }
    }
}

pub(super) fn retain_panic(
    state: &mut super::state::State,
    payload: Box<dyn std::any::Any + Send>,
) -> Arc<OwnerError> {
    let db = state
        .db
        .take()
        .expect("panic follows connection acquisition");
    let cause = Arc::new(OwnerError::WorkspacePanicked(WorkspacePanic {
        payload: Mutex::new(payload),
        _connection: Mutex::new(std::mem::ManuallyDrop::new(db)),
    }));
    state.failure = Some(cause.clone());
    cause
}
