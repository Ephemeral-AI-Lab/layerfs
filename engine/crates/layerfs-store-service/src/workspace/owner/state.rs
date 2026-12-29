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
    pub stopping: bool,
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
    /// Live maintenance holds (`hold.rs`) in the bits below [`DEFERRED`],
    /// and the [`DEFERRED`] and [`RETIRED`] marks: while any hold is taken or
    /// the connection is retired, no step of queued maintenance runs.
    /// Outside the lock, so a hold or a retirement lands while the reclaim
    /// thread keeps retaking it and stops it at its next step.
    pub held: AtomicU32,
    /// Foreground jobs and reply attempts waiting for the lock: the reclaim
    /// thread takes no step while any waits (`reclaim::step::turn`).
    pub waiting: AtomicU32,
    /// The reclaim thread stood aside for a waiting caller: the next caller
    /// to give the lock up hands the Workspace back (`hand_back`).
    pub parked: AtomicBool,
    /// The Workspace is in the reclaim thread's queue.
    pub queued: AtomicBool,
    pub reclaimer: Arc<Reclaimer>,
}
/// The mark of [`Shared::held`] a deferred job leaves when it readied
/// maintenance (a Commit's release, a terminal close): no step runs until a
/// later job, reply attempt, `reclaim` or an ending terminal hold hands the
/// queue over. An observation does not. A mutation short of room still runs
/// the queue (`reclaim::step::make_room`).
pub const DEFERRED: u32 = 1 << 30;
/// The mark of [`Shared::held`] that retires the connection: it is closing
/// or its publication is revoked, and it is never queued again. Set without
/// the lock, so terminal suppression never waits for a job or a step.
pub const RETIRED: u32 = 1 << 31;
impl Shared {
    pub fn new(namespace: i64, reclaimer: Arc<Reclaimer>) -> Self {
        Self {
            namespace,
            parked: AtomicBool::new(false),
            queued: AtomicBool::new(false),
            reclaimer,
            route: OnceLock::new(),
            state: Mutex::new(State {
                db: None,
                work: OwnerWork::default(),
                stopping: false,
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
        self.0.hand_back(false);
    }
}
impl Shared {
    /// Marks the Workspace broken with `cause` unless it already is, and
    /// answers the first cause.
    pub fn break_with(&self, state: &mut State, cause: OwnerError) -> Arc<OwnerError> {
        // End the connection under the job lock. Only this cause survives the
        // job, even if the caller kept the Workspace open for inspection.
        let first = self.broken.get_or_init(|| Arc::new(cause));
        state.no_space_maintenance = None;
        drop(state.db.take());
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
        state.asleep += 1;
        let mut state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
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
    /// Queues this Workspace for the reclaim thread when the caller saw work
    /// (`wanted`) or the thread had stood aside. A foreground caller calls it
    /// as it gives the lock up, or before it waits for one of the others.
    pub fn hand_back(self: &Arc<Self>, wanted: bool) {
        // The thread parks under the lock, for a caller that waits: that
        // caller has held the lock since, so a plain read shows it the flag.
        let parked =
            self.parked.load(Ordering::Acquire) && self.parked.swap(false, Ordering::AcqRel);
        if parked | wanted {
            self.reclaimer.signal(self);
        }
    }
    /// Gives the reclaim thread the queue, what a deferred job left included.
    pub fn hand_over(self: &Arc<Self>) {
        self.defer(false);
        self.hand_back(true);
    }
    /// Leaves what a deferred job readied queued, or ends that.
    pub fn defer(&self, deferred: bool) {
        if deferred {
            self.held.fetch_or(DEFERRED, Ordering::AcqRel);
        } else if self.held.load(Ordering::Acquire) & DEFERRED != 0 {
            self.held.fetch_and(!DEFERRED, Ordering::AcqRel);
        }
    }
    /// Whether no step may run for a hold or a retirement. What a deferred
    /// job left does not count.
    pub fn maintenance_held(&self) -> bool {
        self.held.load(Ordering::Acquire) & !DEFERRED != 0
    }
    /// Whether a step may not run now, for any of the marks.
    pub fn maintenance_deferred(&self) -> bool {
        self.held.load(Ordering::Acquire) != 0
    }
    /// The connection is closing or revoked: no step and no Mutation,
    /// Source or readiness job runs again.
    pub fn retired(&self) -> bool {
        self.held.load(Ordering::SeqCst) & RETIRED != 0
    }
    pub fn retire(&self) {
        self.held.fetch_or(RETIRED, Ordering::SeqCst);
    }
}
pub fn elapsed(start: Instant) -> u64 {
    start.elapsed().as_nanos().min(u64::MAX as u128) as u64
}
