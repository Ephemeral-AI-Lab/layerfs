//! One Workspace lock: connection, open state, lifecycle and counted work.
use super::{jobs::OwnerError, reclaim::drainer::Reclaimer, roster::backing::Backing};
use crate::{OwnerWork, ServiceClass};
use layerfs_overlay::{Overlay, OverlayError};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, TryLockError};
use std::time::Instant;

pub struct State {
    pub db: Option<Box<Overlay>>,
    pub work: OwnerWork,
    /// A maintenance step refused for lack of space: no step runs until a
    /// capture asks again (`reclaim::step::ask_again`).
    pub no_space_maintenance: Option<Arc<OverlayError>>,
    pub cursor: layerfs_overlay::MaintenanceCursor,
    /// Bytes of mutation made while maintenance was due that no step has
    /// matched since (`reclaim::step::charge`).
    pub owed: u64,
    pub initial: Option<Arc<layerfs_overlay::CreationWork>>,
    pub backing: Option<Arc<Backing>>,
    /// Captures waiting for earlier reply attempts, and known installs
    /// waiting for earlier base sources: their frontiers stay finite.
    pub captures_waiting: u32,
    pub installs_waiting: u32,
    /// Merged Commits between their check of the active rows and their
    /// install (`hold.rs` `MutationHold`): mutations wait behind them.
    pub mutation_holds: u32,
    /// Callers asleep on `Shared::changed`, each counted under the lock
    /// before it sleeps (`Shared::sleep`).
    pub asleep: u32,
}
pub struct Shared {
    pub namespace: i64,
    pub route: OnceLock<layerfs_vfs::Route>,
    pub state: Mutex<State>,
    pub changed: Condvar,
    /// The first failure this Workspace cannot recover from: every later job
    /// is refused with it, and only a terminal close ends the Workspace. Set
    /// under the lock, read without it.
    pub broken: OnceLock<Arc<OwnerError>>,
    /// Live maintenance holds (`hold.rs`): while any is taken, no step of
    /// queued maintenance runs. Outside the lock, so a hold lands while the
    /// reclaim thread keeps retaking it and stops it at its next step.
    pub held: AtomicU32,
    /// Foreground jobs and reply attempts waiting for the lock: the reclaim
    /// thread takes no step while any waits (`reclaim::step::turn`).
    pub waiting: AtomicU32,
    /// Revocation stops maintenance and new admission even while a job
    /// owns the connection lock. Taking the database ends all access.
    pub stopping: AtomicBool,
    /// A caller has handed work to the worker. Only the FIFO owns queue
    /// membership. A turn yielding to a foreground caller leaves this set.
    pub runnable: AtomicBool,
    pub reclaimer: Arc<Reclaimer>,
}
impl Shared {
    pub fn new(namespace: i64, reclaimer: Arc<Reclaimer>) -> Self {
        Self {
            namespace,
            stopping: AtomicBool::new(false),
            runnable: AtomicBool::new(false),
            reclaimer,
            route: OnceLock::new(),
            state: Mutex::new(State {
                db: None,
                work: OwnerWork::default(),
                no_space_maintenance: None,
                cursor: layerfs_overlay::MaintenanceCursor::default(),
                owed: 0,
                initial: None,
                backing: None,
                captures_waiting: 0,
                installs_waiting: 0,
                mutation_holds: 0,
                asleep: 0,
            }),
            changed: Condvar::new(),
            broken: OnceLock::new(),
            held: AtomicU32::new(0),
            waiting: AtomicU32::new(0),
        }
    }
}
impl State {
    /// Take the connection once. The last file owner needs the checked
    /// result even when an earlier job already broke the Workspace.
    pub fn close_database(&mut self) -> Result<(), Arc<OwnerError>> {
        let mut close = || {
            self.db.take().map_or(Ok(()), |db| {
                db.close_database()
                    .map_err(|cause| Arc::new(OwnerError::Overlay(cause)))
            })
        };
        match &self.backing {
            Some(backing) => backing.closed.get_or_init(close).clone(),
            None => close(),
        }
    }

    /// A later mutation waits behind a waiting Capture or a held merged
    /// install, and a later source acquisition behind a waiting known install.
    pub fn behind_frontier(&self, class: ServiceClass) -> bool {
        match class {
            ServiceClass::Mutation => self.captures_waiting != 0 || self.mutation_holds != 0,
            ServiceClass::Source => self.installs_waiting != 0,
            _ => false,
        }
    }
    /// Enters or leaves the waiting frontier of one Capture or install. True
    /// when one left: jobs that waited behind it may now run.
    pub fn front(
        &mut self,
        ready: Option<super::jobs::Readiness>,
        fronted: &mut bool,
        wanted: bool,
    ) -> bool {
        let count = match ready {
            Some(super::jobs::Readiness::Capture) => &mut self.captures_waiting,
            Some(super::jobs::Readiness::Install(_)) => &mut self.installs_waiting,
            Some(super::jobs::Readiness::Serving) | None => return false,
        };
        match (*fronted, wanted) {
            (false, true) => *count += 1,
            (true, false) => *count -= 1,
            _ => return false,
        }
        *fronted = wanted;
        !wanted
    }
}
/// Hands the Workspace back when a foreground caller leaves, by any path: the
/// reclaim thread may have stood aside for it. Declare it before the lock
/// guard, so it drops after the lock is released.
pub struct HandBack<'a>(pub &'a Arc<Shared>);
impl Drop for HandBack<'_> {
    fn drop(&mut self) {
        self.0.hand_back();
    }
}
impl Shared {
    /// Marks the Workspace broken with `cause` unless it already is, and
    /// answers the first cause.
    pub fn break_with(&self, state: &mut State, cause: OwnerError) -> Arc<OwnerError> {
        let first = self.broken.get_or_init(|| Arc::new(cause));
        state.no_space_maintenance = None;
        self.runnable.store(false, Ordering::Release);
        // Stop will report any close failure without losing the job's cause.
        let _ = state.close_database();
        first.clone()
    }
    /// Takes the lock as a foreground caller, counted in `waiting` while it
    /// waits, so the reclaim thread takes no step ahead of it. The caller
    /// holds a `HandBack`.
    pub fn foreground<T>(&self, lock: impl FnOnce() -> T) -> T {
        self.waiting.fetch_add(1, Ordering::AcqRel);
        let locked = lock();
        self.waiting.fetch_sub(1, Ordering::AcqRel);
        locked
    }
    /// Takes the lock as `foreground` and says how long that took. A free
    /// lock is taken at once: no caller waited, so no clock is read and none
    /// is announced to the reclaim thread.
    pub fn enter(&self) -> Result<(MutexGuard<'_, State>, u64), OwnerError> {
        match self.state.try_lock() {
            Ok(state) => return Ok((state, 0)),
            Err(TryLockError::Poisoned(_)) => return Err(OwnerError::Stopped),
            Err(TryLockError::WouldBlock) => {}
        }
        let requested = Instant::now();
        let state = self
            .foreground(|| self.state.lock())
            .map_err(|_| OwnerError::Stopped)?;
        Ok((state, elapsed(requested)))
    }
    /// Gives the lock up and sleeps until another holder leaves.
    pub fn sleep<'a>(&self, mut state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        // Revocation cannot take this lock and may race the transition
        // to sleep. Recheck admission even if its notification came first.
        state.asleep += 1;
        let (mut state, _) = self
            .changed
            .wait_timeout(state, std::time::Duration::from_millis(100))
            .unwrap_or_else(|e| e.into_inner());
        state.asleep -= 1;
        state
    }
    /// Gives the lock up and wakes every caller asleep on a change. With none
    /// asleep under this hold there is nobody to wake, and no system call is
    /// made: whoever takes the lock later sees this hold's changes itself.
    pub fn leave(&self, state: MutexGuard<'_, State>) {
        let asleep = state.asleep != 0;
        drop(state);
        if asleep {
            self.changed.notify_all();
        }
    }
    /// A waiting caller resumes a turn that stood aside for it. A deferred
    /// release cancels even an old wake already in the FIFO.
    pub fn hand_back(self: &Arc<Self>) {
        if self.runnable.load(Ordering::Acquire) {
            self.reclaimer.signal(self);
        }
    }
    pub fn hand_over(self: &Arc<Self>) {
        self.runnable.store(true, Ordering::Release);
        self.hand_back();
    }
}
pub fn elapsed(start: Instant) -> u64 {
    start.elapsed().as_nanos().min(u64::MAX as u128) as u64
}
