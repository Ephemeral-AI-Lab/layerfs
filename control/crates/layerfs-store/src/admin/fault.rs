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
    /// Inside the control worker `store.upgrade` event scope.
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
