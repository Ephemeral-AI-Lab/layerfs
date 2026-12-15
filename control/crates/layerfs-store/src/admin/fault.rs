//! Test-only fault injection and wait controls for Store panic recovery
//! (`#214`), compiled only when `store-fault` is enabled.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// One-shot panic injection points inside Store control paths.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(usize)]
pub enum FaultPoint {
    /// Inside the background Store idle reaper tick.
    ReaperTick = 0,
    /// Just before the control worker `store.upgrade` request goes out.
    WorkerUpgrade = 1,
    /// Inside `Shown::transfer` worker execution before `sending`.
    BackupTransfer = 2,
    /// Inside `Shown::transfer` upload after `ended::sending` ran.
    BackupTransferAfterSending = 3,
}

static ARMED: [AtomicBool; 4] = [
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
];
static REAPER_WAKE: (Mutex<u64>, Condvar) = (Mutex::new(0), Condvar::new());
static REAPER_FAILURE: Mutex<Option<String>> = Mutex::new(None);
static REAPER_IDLE: Mutex<Option<Duration>> = Mutex::new(None);
static STORE_LOCK_WAIT: Mutex<Option<Duration>> = Mutex::new(None);

/// Where an export's tracking setup can meet a concurrent export or sweep
/// of the same Store (stopfix A5).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExportRace {
    /// The shared exports folder exists; this export holds no lock yet.
    FolderReady,
    /// The export's `.tmp-<id>` tracking file exists, not yet locked.
    TmpCreated,
}

type ExportHook = Box<dyn FnMut(ExportRace)>;

thread_local! {
    static EXPORT_HOOK: std::cell::RefCell<Option<ExportHook>> =
        const { std::cell::RefCell::new(None) };
}

/// Clears this thread's export hook when dropped.
pub struct ExportHookGuard(());

impl Drop for ExportHookGuard {
    fn drop(&mut self) {
        EXPORT_HOOK.with(|slot| *slot.borrow_mut() = None);
    }
}

/// Runs `hook` at each [`ExportRace`] point an export on this thread
/// reaches, until the guard drops.
pub fn on_export_race(hook: impl FnMut(ExportRace) + 'static) -> ExportHookGuard {
    EXPORT_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    ExportHookGuard(())
}

/// Runs this thread's export hook at `point`, taken out while it runs.
pub(crate) fn export_race(point: ExportRace) {
    let Some(mut hook) = EXPORT_HOOK.with(|slot| slot.borrow_mut().take()) else {
        return;
    };
    hook(point);
    EXPORT_HOOK.with(|slot| *slot.borrow_mut() = Some(hook));
}

/// The dead-staging sweep `project.export` and the Store maintenance calls
/// run first, for a test to run at an [`ExportRace`] point.
pub fn sweep_export_staging(home: &std::path::Path, store: &str) {
    crate::data::project::export::sweep_dead_staging(home, store, None);
}

/// Keeps `point` armed until dropped (if not already consumed).
pub struct FaultGuard {
    point: FaultPoint,
}

impl Drop for FaultGuard {
    fn drop(&mut self) {
        ARMED[self.point as usize].store(false, Ordering::Release);
    }
}

/// Arms a one-shot panic at `point`; disarms automatically on drop.
pub fn arm(point: FaultPoint) -> FaultGuard {
    ARMED[point as usize].store(true, Ordering::Release);
    FaultGuard { point }
}

/// Panics once if `point` is armed.
pub(crate) fn hit(point: FaultPoint) {
    if ARMED[point as usize].swap(false, Ordering::AcqRel) {
        panic!("store-fault: {point:?}");
    }
}

/// Records the latest reaper panic message so tests can observe recovery.
pub(crate) fn record_reaper_failure(message: String) {
    REAPER_FAILURE.clear_poison();
    *REAPER_FAILURE.lock().unwrap_or_else(|e| e.into_inner()) = Some(message);
}

/// Last reaper failure captured after a tick panic, if any.
pub fn reaper_failure() -> Option<String> {
    REAPER_FAILURE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Clears any previously captured reaper failure.
pub fn clear_reaper_failure() {
    REAPER_FAILURE.clear_poison();
    *REAPER_FAILURE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Waits up to `timeout` in the reaper loop unless woken early by a test.
pub(crate) fn reaper_sleep(timeout: Duration) {
    let (lock, condvar) = &REAPER_WAKE;
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let _ = condvar.wait_timeout(guard, timeout);
}

/// Wakes the background Store reaper immediately for deterministic tests.
pub fn wake_reaper() {
    let (lock, condvar) = &REAPER_WAKE;
    let mut seq = lock.lock().unwrap_or_else(|e| e.into_inner());
    *seq = seq.wrapping_add(1);
    condvar.notify_all();
}

/// Temporarily overrides the Store reaper idle timeout while the guard lives.
pub struct IdleGuard(Option<Duration>);

impl Drop for IdleGuard {
    fn drop(&mut self) {
        REAPER_IDLE.clear_poison();
        *REAPER_IDLE.lock().unwrap_or_else(|e| e.into_inner()) = self.0;
    }
}

/// Overrides the idle timeout used by `reaper()` ticks until dropped.
pub fn set_reaper_idle(idle: Duration) -> IdleGuard {
    REAPER_IDLE.clear_poison();
    let mut guard = REAPER_IDLE.lock().unwrap_or_else(|e| e.into_inner());
    let previous = guard.replace(idle);
    IdleGuard(previous)
}

pub(crate) fn reaper_idle_override() -> Option<Duration> {
    *REAPER_IDLE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Restores the Store lock's bounded wait when dropped.
pub struct LockWaitGuard(Option<Duration>);

impl Drop for LockWaitGuard {
    fn drop(&mut self) {
        STORE_LOCK_WAIT.clear_poison();
        *STORE_LOCK_WAIT.lock().unwrap_or_else(|e| e.into_inner()) = self.0;
    }
}

/// Bounds every wait for a Store's lock that would wait the full
/// `entity::WAIT` to `wait` until dropped, so a test of a lock held past
/// the bound does not wait two minutes. A shorter wait (a zero-wait try)
/// is kept as it is.
pub fn set_store_lock_wait(wait: Duration) -> LockWaitGuard {
    STORE_LOCK_WAIT.clear_poison();
    let mut guard = STORE_LOCK_WAIT.lock().unwrap_or_else(|e| e.into_inner());
    let previous = guard.replace(wait);
    LockWaitGuard(previous)
}

/// The wait a Store's lock takes for `wait`: the test's bound in place of
/// the full `entity::WAIT`.
pub(crate) fn store_lock_wait(wait: Duration) -> Duration {
    match *STORE_LOCK_WAIT.lock().unwrap_or_else(|e| e.into_inner()) {
        Some(bound) if wait == layerfs_home::lock::entity::WAIT => bound,
        _ => wait,
    }
}
