//! Calling-thread jobs under one Workspace connection lock.
use super::{
    reclaim::step,
    state::{elapsed, HandBack, Shared, State},
    work::Running,
};
use crate::{JobWork, OwnerWork, ServiceClass};
use layerfs_overlay::{DatabaseProfile, OpenDisposals, Overlay, OverlayError, ProfileConfig};
use layerfs_vfs::Route;
use std::{
    fmt, io,
    panic::{catch_unwind, AssertUnwindSafe},
    path::Path,
    sync::{atomic::Ordering, Arc, Mutex, MutexGuard},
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
    /// Maintenance refused for lack of space, refusing a capture whose
    /// fold-back has stopped. The next capture tries it again.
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
}
impl fmt::Debug for WorkspacePanic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let payload = self.payload.lock().unwrap_or_else(|e| e.into_inner());
        let message = (payload.downcast_ref::<&str>().copied())
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("no message");
        write!(f, "a Workspace job panicked: {message}")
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
    /// A live kernel operation, distinct from teardown and release jobs.
    Serving,
    Capture,
    CaptureIfDirty([u8; 32]),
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
                // Reported once by `startup`, and with the first job.
                db.take_work(&mut layerfs_overlay::DatabaseWork::default());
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
        self.job(
            Some(route),
            class,
            ready,
            (Queue::Hand, false),
            move |db, _| action(db).map_err(OwnerError::Overlay),
        )
        .map(|(value, _)| value)
    }
    /// `call` with the receipt of what the job did.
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
        self.job(route, class, ready, (Queue::Hand, true), action)
            .map(|(value, receipt)| (value, receipt.map_or_else(JobWork::default, |r| *r)))
    }
    /// One short operation, as `call`, that leaves the maintenance it readies
    /// queued: the reclaim thread takes no further step, whether the job wrote
    /// or changed memory only. The next `call` of anyone, or `reclaim`, hands
    /// the queue over; terminal close deletes it with the file. Commit's
    /// releases use it so their reclamation follows the reply.
    pub fn call_deferred<T, F>(&self, route: Route, action: F) -> Result<T, OwnerError>
    where
        F: FnOnce(&Overlay) -> layerfs_overlay::OverlayResult<T> + Send + 'static,
    {
        self.job(
            Some(route),
            ServiceClass::General,
            None,
            (Queue::Defer, false),
            move |db, _| action(db).map_err(OwnerError::Overlay),
        )
        .map(|(value, _)| value)
    }
    /// One short read, as `call`, that starts no maintenance and stops none.
    pub(super) fn observe<T, F>(&self, route: Route, action: F) -> Result<T, OwnerError>
    where
        F: FnOnce(&Overlay) -> layerfs_overlay::OverlayResult<T> + Send + 'static,
    {
        self.job(
            Some(route),
            ServiceClass::General,
            None,
            (Queue::Leave, false),
            move |db, _| action(db).map_err(OwnerError::Overlay),
        )
        .map(|(value, _)| value)
    }
    /// Hands the Workspace's ready maintenance to the roster's reclaim
    /// thread, as the end of a job does, and returns: no step runs on this
    /// thread. A failed step is retained as the maintenance failure; it is
    /// not returned here.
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
    /// Runs one job on this thread under the Workspace lock. `observed` asks
    /// for the job's receipt.
    fn job<T, F>(
        &self,
        route: Option<Route>,
        class: ServiceClass,
        ready: Option<Readiness>,
        (queue, observed): (Queue, bool),
        action: F,
    ) -> Result<(T, Option<Box<JobWork>>), OwnerError>
    where
        F: FnOnce(&Overlay, Option<Route>) -> Result<T, OwnerError> + Send + 'static,
    {
        if let Some(pool) = self.roster() {
            let client = route
                .ok_or(OwnerError::InvalidAdmission)
                .and_then(|route| pool.client(route.namespace()));
            return match client {
                Ok(client) => client.job(route, class, ready, (queue, observed), action),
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
        let _back = HandBack(shared);
        let mut job = match Admitted::enter(shared, class, ready) {
            Ok(job) => job,
            Err(cause) => return Err(refuse(cause, action)),
        };
        let db = job.state.db.as_deref().expect("open connection");
        let performed = catch_unwind(AssertUnwindSafe(|| action(db, route)));
        // A failure carries its receipt.
        let ended = job.count(observed || !matches!(performed, Ok(Ok(_))));
        let result = match performed {
            Ok(result) if job.state.db.as_deref().is_some_and(Overlay::broken) => {
                // A caller cannot turn a failed engine into a successful job
                // by catching its error inside the action.
                let cause = result
                    .err()
                    .unwrap_or(OwnerError::Overlay(OverlayError::Broken));
                Err(OwnerError::Retained(
                    shared.break_with(&mut job.state, cause),
                ))
            }
            Ok(result) => result,
            Err(panic) => Err(OwnerError::Retained(retain_panic(
                shared,
                &mut job.state,
                panic,
            ))),
        };
        let backing = match &result {
            Ok(_) => None,
            Err(_) => job.state.backing.clone(),
        };
        let receipt = job.leave(queue, ended);
        match result {
            Ok(value) => Ok((value, receipt)),
            Err(cause) => Err(OwnerError::Attempted(Box::new(WorkspaceCallFailure {
                cause: Box::new(cause),
                work: receipt.map_or_else(JobWork::default, |receipt| *receipt),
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
    /// Closes the connection, a broken one's too, and lets the file go: no
    /// job reads it again. A connection that refuses to close keeps its
    /// handle in the returned failure and breaks the Workspace.
    fn close_held(&self, shared: &Arc<Shared>) -> Result<(), OwnerError> {
        let requested = Instant::now();
        let mut state = shared.state.lock().map_err(|_| OwnerError::Stopped)?;
        let wait = elapsed(requested);
        let start = Instant::now();
        if state.db.is_none() {
            return state.close_database().map_err(OwnerError::Retained);
        }
        let result = state.close_database().map_err(|cause| {
            shared.broken.get_or_init(|| cause.clone());
            OwnerError::Retained(cause)
        });
        state.work.job(ServiceClass::General, wait, elapsed(start));
        shared.leave(state);
        result
    }
    /// Terminal suppression never waits for a job or an in-progress step.
    /// A capture waiting for that step must be allowed to give up instead.
    pub(crate) fn retire_maintenance(&self) {
        if let Ok(shared) = self.connection() {
            shared.stopping.store(true, Ordering::SeqCst);
            shared.changed.notify_all();
        }
    }
    pub(super) fn serving<T, F>(&self, route: Route, action: F) -> Result<T, OwnerError>
    where
        F: FnOnce(&Overlay) -> layerfs_overlay::OverlayResult<T> + Send + 'static,
    {
        self.call(
            route,
            ServiceClass::General,
            Some(Readiness::Serving),
            action,
        )
    }
    pub(crate) fn retired(&self) -> bool {
        self.connection()
            .map_or(true, |shared| shared.stopping.load(Ordering::SeqCst))
    }
    pub(crate) fn cleanup_may_block(&self) -> bool {
        let Ok(shared) = self.connection() else {
            return true;
        };
        if shared.waiting.load(Ordering::Acquire) != 0 {
            return true;
        }
        // Release the connection lock before looking at the drainer.
        let busy = shared
            .state
            .try_lock()
            .map_or(true, |state| state.asleep != 0 || state.mutation_holds != 0);
        busy || shared.reclaimer.running(shared.namespace)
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
        let (mut state, _) = shared.enter()?;
        let start = Instant::now();
        if let Some(cause) = shared.broken.get() {
            return Err(OwnerError::Retained(cause.clone()));
        }
        let Some(db) = state.db.as_deref() else {
            return Err(OwnerError::Stopped);
        };
        let result = db
            .reply_tickets()
            .attempted(publication)
            .map(|_| ())
            .map_err(OwnerError::Overlay);
        let needs_maintenance = db.maintenance_pending();
        let disposals = db.take_open_disposals();
        shared.runnable.store(needs_maintenance, Ordering::Release);
        state.work.reply_attempts = state.work.reply_attempts.saturating_add(1);
        state.work.reply_hold_ns = state.work.reply_hold_ns.saturating_add(elapsed(start));
        let backing = match &result {
            Ok(()) => None,
            Err(_) => state.backing.clone(),
        };
        shared.leave(state);
        drop(disposals);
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
        let shared = self.connection()?;
        let mut state = shared.state.lock().map_err(|_| OwnerError::Stopped)?;
        state.work.observations = state.work.observations.saturating_add(1);
        match shared.broken.get() {
            Some(cause) => Err(OwnerError::Retained(cause.clone())),
            None => Ok(state.no_space_maintenance.clone()),
        }
    }
    /// A mount whose Commit cannot settle has no safe read-only view of
    /// dirty kernel pages. Stop this connection alone and wake its waiters.
    pub(crate) fn break_commit(
        &self,
        route: Route,
        attempt: Option<layerfs_history::CommitAttempt>,
    ) {
        let Ok(shared) = self.connection() else {
            return;
        };
        if shared.route.get() != Some(&route) {
            return;
        }
        let _back = HandBack(shared);
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let id = attempt
            .map(|id| format!(" {}", layerfs_protocol::sdk::hex(id.as_slice())))
            .unwrap_or_default();
        let message = format!(
            "Commit{id} did not settle locally. Unpublished edits may be lost. Check history before discarding this Workspace."
        );
        shared.break_with(&mut state, OwnerError::Io(io::Error::other(message)));
        shared.leave(state);
    }

    /// Why this Workspace of `route` is broken, if it is: the innermost cause
    /// of its first unrecoverable failure. Takes no Workspace lock.
    pub fn broken(&self, route: Route) -> Option<String> {
        let shared = match self.roster() {
            Some(pool) => return pool.client(route.namespace()).ok()?.broken(route),
            None => self.connection().ok()?,
        };
        let cause = shared.broken.get()?;
        let mut inner: &(dyn std::error::Error + 'static) = cause.as_ref();
        while let Some(source) = inner.source() {
            inner = source;
        }
        Some(
            match inner.downcast_ref::<OwnerError>() {
                Some(OwnerError::WorkspacePanicked(panic)) => format!("{panic:?}"),
                _ => inner.to_string(),
            }
            .chars()
            .take(512)
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect(),
        )
    }
}

/// What a job does with the maintenance queue as it gives the lock up.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Queue {
    /// Hands what is ready to the reclaim thread.
    Hand,
    /// Leaves it to a later job: no step runs until then.
    Defer,
    /// Leaves the queue, and who may take it, as they are.
    Leave,
}
/// A job past every check before its effect, holding the lock.
struct Admitted<'a> {
    shared: &'a Arc<Shared>,
    state: MutexGuard<'a, State>,
    class: ServiceClass,
    running: Running,
    wait: u64,
    /// Readiness checks already recorded as their own jobs; the receipt of
    /// the call that ran them reports them with its final job.
    checks: Option<Box<JobWork>>,
}
/// What one job's hold left to do once its outcome is known.
struct Ended {
    receipt: Option<Box<JobWork>>,
    written: u64,
    needs_maintenance: bool,
    disposals: OpenDisposals,
}
impl<'a> Admitted<'a> {
    /// Takes the lock and waits, giving it up between checks, until the job
    /// may run. A refusal comes before any effect.
    fn enter(
        shared: &'a Arc<Shared>,
        class: ServiceClass,
        ready: Option<Readiness>,
    ) -> Result<Self, OwnerError> {
        let (mut state, mut wait) = shared.enter()?;
        // Before readiness: it gives the lock up between steps.
        if class == ServiceClass::Mutation {
            state = step::make_room(shared, state).map_err(|_| OwnerError::Stopped)?;
        }
        let mut asked_capture = matches!(ready, Some(Readiness::Capture));
        if asked_capture {
            step::ask_again(shared, &mut state);
        }
        // A waiting Capture or known install owns a finite frontier: mutations
        // and source acquisitions that arrive later wait behind it here, before
        // any effect, so sustained traffic cannot keep extending what it awaits.
        let mut fronted = false;
        let mut checks: Option<Box<JobWork>> = None;
        loop {
            let refused = (shared.broken.get())
                .map(|cause| OwnerError::Retained(cause.clone()))
                .or_else(|| state.db.is_none().then_some(OwnerError::Stopped));
            if let Some(cause) = refused {
                // Refused before any effect: nothing ran, so no job is counted.
                state.front(ready, &mut fronted, false);
                shared.leave(state);
                return Err(cause);
            }
            if class != ServiceClass::General && shared.stopping.load(Ordering::SeqCst) {
                shared.leave(state);
                return Err(OwnerError::Stopped);
            }
            if state.behind_frontier(class) {
                shared.hand_back();
                let waiting = Instant::now();
                state = shared.sleep(state);
                wait = wait.saturating_add(elapsed(waiting));
                continue;
            }
            let db = state.db.as_deref().expect("live connection");
            let running = Running::begin(db);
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
                Some(Readiness::CaptureIfDirty(expected_base)) => db.state().and_then(|current| {
                    if current.dirty_inodes == 0
                        && current.dirty_directory_entries == 0
                        && current.captured.is_none()
                        && current.consolidating.is_none()
                        && current.base_root == expected_base
                    {
                        Ok(Ok(()))
                    } else {
                        db.capture_ready().and_then(|ready| {
                            Ok(if ready {
                                Ok(())
                            } else {
                                Err(db.state()?.consolidating.is_none())
                            })
                        })
                    }
                }),
                Some(Readiness::Install(capture)) => {
                    db.install_ready(capture)
                        .map(|ready| if ready { Ok(()) } else { Err(true) })
                }
                Some(Readiness::Serving) | None => Ok(Ok(())),
            };
            // This is the admission point for the exact local install. Check
            // after readiness, including the fast path that never slept.
            if ready.is_some() && shared.stopping.load(Ordering::SeqCst) {
                state.front(ready, &mut fronted, false);
                shared.leave(state);
                return Err(OwnerError::Stopped);
            }
            if matches!(observed_ready, Ok(Ok(()))) {
                state.front(ready, &mut fronted, false);
                return Ok(Self {
                    shared,
                    state,
                    class,
                    running,
                    wait,
                    checks,
                });
            }
            let hold = running.end(db);
            let mut check = JobWork::one(wait, &hold);
            let db_broken = {
                let State { db, work, .. } = &mut *state;
                work.job(class, wait, hold.ns);
                let db = db.as_deref().expect("live connection");
                work.foreground(&hold, db, Some(&mut check));
                db.broken()
            };
            checks.get_or_insert_with(Box::default).add(&check);
            if !asked_capture
                && matches!(ready, Some(Readiness::CaptureIfDirty(_)))
                && matches!(observed_ready, Ok(Err(_)))
            {
                asked_capture = true;
                step::ask_again(shared, &mut state);
            }
            let frontier = matches!(observed_ready, Ok(Err(true)));
            let refused = match observed_ready {
                // A capture behind a fold-back: only a step ends that wait,
                // and none runs after one that failed since the capture came.
                Ok(Err(false)) => state
                    .no_space_maintenance
                    .clone()
                    .map(OwnerError::MaintenanceStopped),
                Ok(_) => None,
                Err(cause) if db_broken => Some(OwnerError::Retained(
                    shared.break_with(&mut state, OwnerError::Overlay(cause)),
                )),
                Err(cause) => Some(OwnerError::Overlay(cause)),
            };
            if let Some(cause) = refused {
                state.front(ready, &mut fronted, false);
                shared.leave(state);
                return Err(cause);
            }
            if state.front(ready, &mut fronted, frontier) && state.asleep != 0 {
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
            state = shared.sleep(state);
            wait = elapsed(waiting);
        }
    }
    /// Counts the job that just ran, with a receipt when one is asked for.
    fn count(&mut self, observed: bool) -> Ended {
        let state = &mut *self.state;
        let db = state.db.as_deref().expect("open connection");
        let hold = self.running.end(db);
        let broken = db.broken();
        let mut receipt = observed.then(|| Box::new(JobWork::one(self.wait, &hold)));
        state.work.job(self.class, self.wait, hold.ns);
        state.work.foreground(&hold, db, receipt.as_deref_mut());
        if let Some(initial) = state.initial.take() {
            state.work.sql_foreground.accumulate(initial.sql);
            state
                .work
                .allocation_foreground
                .accumulate(initial.allocation);
            if let Some(receipt) = &mut receipt {
                receipt.sql.accumulate(initial.sql);
                receipt.allocation.accumulate(initial.allocation);
            }
        }
        if let (Some(receipt), Some(checks)) = (&mut receipt, self.checks.take()) {
            receipt.add(&checks);
        }
        Ended {
            receipt,
            written: hold.payload.write_input_bytes,
            needs_maintenance: !broken && db.maintenance_pending(),
            disposals: db.take_open_disposals(),
        }
    }
    /// Gives the lock up and hands on what the job left.
    fn leave(mut self, queue: Queue, ended: Ended) -> Option<Box<JobWork>> {
        let shared = self.shared;
        let Ended {
            receipt,
            written,
            needs_maintenance,
            disposals,
        } = ended;
        // Decide under the job lock, before any queued turn can run.
        let hand = queue == Queue::Hand;
        if queue != Queue::Leave {
            shared
                .runnable
                .store(hand && needs_maintenance, Ordering::Release);
        }
        // A mutation is charged against the queue it leaves behind, and helps
        // with it only once the reclaim thread has fallen far behind.
        let behind = hand
            && self.class == ServiceClass::Mutation
            && step::charge(shared, &mut self.state, written);
        shared.leave(self.state);
        drop(disposals);
        if behind {
            step::assist(shared);
        }
        receipt
    }
}

/// Breaks the Workspace with a panic and closes its connection: a panic
/// leaves the engine's state unknown, so no later job may use it.
pub(super) fn retain_panic(
    shared: &Shared,
    state: &mut State,
    payload: Box<dyn std::any::Any + Send>,
) -> Arc<OwnerError> {
    shared.break_with(
        state,
        OwnerError::WorkspacePanicked(WorkspacePanic {
            payload: Mutex::new(payload),
        }),
    )
}
