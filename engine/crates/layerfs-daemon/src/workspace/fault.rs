//! Test-only fault switches for daemon control custody and reclaim panic
//! recovery tests (#214), compiled only when `daemon-fault` is enabled.
use layerfs_vfs::ports::mount::{Fence, MountServices, RequestServices, ServiceError};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub use layerfs_store_service::workspace::owner::reclaim::fault::{
    arm as arm_reclaim, FaultGuard as ReclaimFaultGuard, FaultPoint as ReclaimFaultPoint,
};

/// One-shot panic injection points inside daemon workspace operations.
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
    /// Refuse a real FUSE mount before publishing Ready, keeping its session.
    AttachStillMounted = 4,
    /// Inside an NFS export: one kernel request panics.
    ExportRequest = 5,
}

static ARMED: [AtomicBool; 6] = [const { AtomicBool::new(false) }; 6];

/// Inject only on the export route, never on another mount using the same port.
pub(crate) struct Export(pub(crate) crate::Mounted);

impl MountServices for Export {
    fn request(&self, fence: &Fence) -> Result<Arc<dyn RequestServices>, ServiceError> {
        hit(FaultPoint::ExportRequest);
        self.0.request(fence)
    }
}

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
    if take(point) {
        panic!("daemon-fault: {point:?}");
    }
}

pub(crate) fn take(point: FaultPoint) -> bool {
    ARMED[point as usize].swap(false, Ordering::AcqRel)
}
