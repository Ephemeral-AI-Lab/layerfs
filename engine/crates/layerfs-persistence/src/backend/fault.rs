//! Test-only fault injection switches for Store panic recovery (`#214`),
//! compiled only when the `store-fault` feature is enabled.
use std::sync::atomic::{AtomicBool, Ordering};

/// One-shot panic injection points inside Store persistence paths.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(usize)]
pub enum FaultPoint {
    /// Inside SQLite `upgrade` scoped watcher section.
    SqliteUpgrade = 0,
    /// Inside PostgreSQL `upgrade` scoped cancel-watcher section.
    PostgresUpgrade = 1,
    /// Inside SQLite WAL `Checkpointer` pass under its `pass` lock.
    CheckpointPass = 2,
}

static ARMED: [AtomicBool; 3] = [
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
];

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
