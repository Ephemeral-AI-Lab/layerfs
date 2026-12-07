//! Test-only fault switches for `layerfs-reclaim` panic recovery (#214),
//! compiled only when the `daemon-fault` feature is enabled.
use std::sync::atomic::{AtomicBool, Ordering};

/// One-shot panic injection points inside Workspace reclaim.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(usize)]
pub enum FaultPoint {
    /// Inside `reclaim::step` before `db.maintain` (under `shared.state` lock).
    StepBeforeMaintain = 0,
    /// Inside `reclaim::step` after `db.maintain` (`diagnostics`/`record` path,
    /// under `shared.state` lock).
    StepAfterMaintain = 1,
    /// Inside `drainer::run` after `RunningGuard` acquired `queue.running`.
    TurnLoop = 2,
}

static ARMED: [AtomicBool; 3] = [
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
];

/// Keeps `point` armed until dropped.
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
        panic!("daemon-fault: {point:?}");
    }
}
