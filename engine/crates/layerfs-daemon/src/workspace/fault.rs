//! Test-only fault switches for daemon control custody and reclaim panic
//! recovery tests (#214), and for the APFSX merged-install full-reset
//! fallback, compiled only when `daemon-fault` is enabled.
use std::sync::atomic::{AtomicBool, Ordering};

pub use layerfs_store_service::workspace::owner::reclaim::fault::{
    arm as arm_reclaim, FaultGuard as ReclaimFaultGuard, FaultPoint as ReclaimFaultPoint,
};

/// One-shot injection points inside daemon workspace operations: a panic,
/// except where a point says otherwise.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(usize)]
pub enum FaultPoint {
    /// Inside `Service::commit` while `Activity::Committing`, before publish.
    CommitPublish = 0,
    /// Inside `Service::commit` while `Activity::Committing`, after publish/invalidate.
    CommitAfterRun = 1,
    /// Inside `attach` / `attach_export` while `Activity::Attaching`.
    AttachMount = 2,
    /// Inside `unmount` / `force_unmount` while `Activity::Closing`.
    TeardownClose = 3,
    /// Inside APFSX `reconcile_installed`, before any change: not a panic;
    /// the patch reports it cannot prove the Manifest describes the shown
    /// root, so the merged install takes the full reset.
    ApfsReconcileUnprovable = 4,
    /// Inside APFSX `unmount_only` with `force=true`: returns `EPERM` instead
    /// of calling `unmount(2)`.
    ApfsForceUnmountEperm = 5,
    /// Inside APFSX `unmount_only` with `force=true`: returns `EBUSY` instead
    /// of calling `unmount(2)`.
    ApfsForceUnmountEbusy = 6,
}

static ARMED: [AtomicBool; 7] = [
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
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

/// Arms a one-shot fault at `point`; disarms automatically on drop.
pub fn arm(point: FaultPoint) -> FaultGuard {
    ARMED[point as usize].store(true, Ordering::Release);
    FaultGuard { point }
}

/// Panics once if `point` is armed.
pub(crate) fn hit(point: FaultPoint) {
    if fires(point) {
        panic!("daemon-fault: {point:?}");
    }
}

/// True once if `point` is armed, for a point that is not a panic.
pub(crate) fn fires(point: FaultPoint) -> bool {
    ARMED[point as usize].swap(false, Ordering::AcqRel)
}
