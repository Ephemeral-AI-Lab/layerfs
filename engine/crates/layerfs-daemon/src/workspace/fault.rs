//! Test-only fault switches for daemon control custody, mount request and
//! reclaim panic recovery tests (#214), compiled only when `daemon-fault` is
//! enabled.
use layerfs_overlay::{
    KernelCookieOffer, KernelDirectoryAttribute, KernelDirectoryAttributeCandidate,
    KernelDirectoryAttributeScope, KernelMount, Publication,
};
use layerfs_vfs::ports::mount::{
    Fence, MountServices, RequestServices, ServiceError, ServiceFuture, ServiceReply,
};
use layerfs_vfs::{
    BaseView, JobOutcome, KernelDirectoryWindow, KernelMutationOutcome, KernelReadOperation,
    KernelReadOutcome, KernelVisitRequest, KernelWindow, VisitFacts, WriteData,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub use layerfs_store_service::workspace::owner::reclaim::fault::{
    arm as arm_reclaim, FaultGuard as ReclaimFaultGuard, FaultPoint as ReclaimFaultPoint,
};

/// How long a request waits at a pause, and a test for a request to reach
/// one. A pause nobody releases ends on its own.
const WAIT: Duration = Duration::from_secs(30);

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
    /// Inside a READ's `read_visit`, before its owner job.
    FuseReadPanic = 4,
    /// Inside a mutation's `mutate_visit` before its owner job: a writeback
    /// mount's WRITE that an `fsync` of the Commit drain writes out.
    FuseWriteoutPanic = 5,
    /// Inside an NFS call's `observe_visit` or `mutate_visit`, before its
    /// owner job.
    NfsRequestPanic = 6,
    /// Inside NFS `close_file` during teardown `Kernel::release`.
    NfsClosePanic = 7,
}

static ARMED: [AtomicBool; 8] = [
    AtomicBool::new(false),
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

/// Where a mount request waits until its pause is released.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(usize)]
pub enum PauseSite {
    /// An NFS call's `observe_visit` (LOOKUP, GETATTR, OPEN, OPENDIR or
    /// READ), before its owner job: nothing of the engine is held yet.
    NfsObserve = 0,
    /// A mutation whose owner job applied and published its ticket: the
    /// reply attempt that confirms the ticket is still owed.
    MountMutateAfterApplied = 1,
}
/// What a paused request is told when its pause is released.
#[derive(Debug)]
enum Release {
    GoOn,
    Panic,
}
struct Paused {
    entered: Sender<()>,
    release: Receiver<Release>,
}
/// One armed pause per site; the first request to reach a site takes it.
static PAUSE: [Mutex<Option<Paused>>; 2] = [Mutex::new(None), Mutex::new(None)];

/// Arms `site` so the next request to reach it waits there. The pause is
/// released when the guard is dropped, so a request never outwaits a test.
pub fn arm_pause(site: PauseSite) -> PauseGuard {
    let (entered, reached) = mpsc::channel();
    let (release, released) = mpsc::channel();
    *PAUSE[site as usize]
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(Paused {
        entered,
        release: released,
    });
    PauseGuard {
        site,
        reached,
        release,
    }
}

/// The hold on one armed pause.
pub struct PauseGuard {
    site: PauseSite,
    reached: Receiver<()>,
    release: Sender<Release>,
}
impl PauseGuard {
    /// Waits until a request reached the site.
    pub fn entered(&self) {
        self.reached
            .recv_timeout(WAIT)
            .expect("no request reached the pause");
    }
    /// Lets the paused request go on.
    pub fn resume(&self) {
        let _ = self.release.send(Release::GoOn);
    }
    /// Ends the paused request with a panic, as a request the route lost.
    pub fn panic_now(&self) {
        let _ = self.release.send(Release::Panic);
    }
}
impl Drop for PauseGuard {
    fn drop(&mut self) {
        *PAUSE[self.site as usize]
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.resume();
    }
}
/// Holds the calling request at `site` until its pause is released.
fn hold(site: PauseSite) {
    let paused = PAUSE[site as usize]
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    let Some(paused) = paused else {
        return;
    };
    let _ = paused.entered.send(());
    if let Ok(Release::Panic) = paused.release.recv_timeout(WAIT) {
        panic!("daemon-fault: {site:?}");
    }
}

/// A mount's services with the fault switches in front of them.
struct FaultMount {
    inner: Arc<dyn MountServices>,
}
/// Serves `inner` with [`FaultPoint`] and [`PauseSite`] in front of it.
pub fn wrap_mount(inner: Arc<dyn MountServices>) -> Arc<dyn MountServices> {
    Arc::new(FaultMount { inner })
}
impl MountServices for FaultMount {
    fn request(&self, fence: &Fence) -> Result<Arc<dyn RequestServices>, ServiceError> {
        Ok(Arc::new(FaultRequest {
            inner: self.inner.request(fence)?,
        }))
    }
    fn request_retained(&self) {
        self.inner.request_retained();
    }
}
/// One request's services over `inner`.
struct FaultRequest {
    inner: Arc<dyn RequestServices>,
}
impl RequestServices for FaultRequest {
    fn directory_visit(
        &self,
        mount: KernelMount,
        serial: u64,
        handle: u64,
        offset: u64,
        after: Option<Vec<u8>>,
        attributes: bool,
    ) -> ServiceFuture<'_, ServiceReply<Arc<KernelDirectoryWindow>>> {
        self.inner
            .directory_visit(mount, serial, handle, offset, after, attributes)
    }
    fn directory_attributes(
        &self,
        scope: KernelDirectoryAttributeScope,
        candidates: Vec<KernelDirectoryAttributeCandidate>,
    ) -> ServiceFuture<'_, ServiceReply<Vec<KernelDirectoryAttribute>>> {
        self.inner.directory_attributes(scope, candidates)
    }
    fn publish_cookies(
        &self,
        offer: KernelCookieOffer,
        names: Vec<Vec<u8>>,
    ) -> ServiceFuture<'_, ServiceReply<()>> {
        self.inner.publish_cookies(offer, names)
    }
    fn close_directory(
        &self,
        mount: KernelMount,
        serial: u64,
        handle: u64,
    ) -> ServiceFuture<'_, ServiceReply<()>> {
        self.inner.close_directory(mount, serial, handle)
    }
    fn read_visit(
        &self,
        mount: KernelMount,
        serial: u64,
        handle: Option<u64>,
        offset: u64,
        length: u32,
    ) -> ServiceFuture<'_, ServiceReply<Arc<KernelWindow>>> {
        hit(FaultPoint::FuseReadPanic);
        self.inner.read_visit(mount, serial, handle, offset, length)
    }
    fn close_file(
        &self,
        mount: KernelMount,
        serial: u64,
        handle: u64,
    ) -> ServiceFuture<'_, ServiceReply<()>> {
        hit(FaultPoint::NfsClosePanic);
        self.inner.close_file(mount, serial, handle)
    }
    fn provider_failure(&self) -> Result<Option<ServiceError>, ServiceError> {
        self.inner.provider_failure()
    }
    fn failed_base_read(&self, step: ServiceError) -> ServiceError {
        self.inner.failed_base_read(step)
    }
    fn observe_visit(
        &self,
        mount: KernelMount,
        request: u64,
        serial: u64,
        handle: Option<u64>,
        operation: KernelReadOperation,
        facts: Arc<VisitFacts>,
    ) -> ServiceFuture<'_, ServiceReply<Arc<KernelReadOutcome>>> {
        hit(FaultPoint::NfsRequestPanic);
        hold(PauseSite::NfsObserve);
        self.inner
            .observe_visit(mount, request, serial, handle, operation, facts)
    }
    fn base(&self) -> ServiceFuture<'_, BaseView> {
        self.inner.base()
    }
    fn mutate_visit(
        &self,
        request: KernelVisitRequest,
    ) -> ServiceFuture<'_, ServiceReply<Arc<KernelMutationOutcome>>> {
        hit(FaultPoint::FuseWriteoutPanic);
        hit(FaultPoint::NfsRequestPanic);
        let future = self.inner.mutate_visit(request);
        Box::pin(async move {
            let reply = future.await?;
            if let Ok(JobOutcome::Applied { .. }) = &reply.get().result {
                hold(PauseSite::MountMutateAfterApplied);
            }
            Ok(reply)
        })
    }
    fn recognize(&self, serial: u64, offset: u64, data: WriteData) -> ServiceFuture<'_, WriteData> {
        self.inner.recognize(serial, offset, data)
    }
    fn forget(
        &self,
        mount: KernelMount,
        serial: u64,
        count: u64,
        lookup_owner: Option<u64>,
    ) -> ServiceFuture<'_, ServiceReply<()>> {
        self.inner.forget(mount, serial, count, lookup_owner)
    }
    fn reserve_serial(&self) -> Result<Option<u64>, ServiceError> {
        self.inner.reserve_serial()
    }
    fn reply_attempted(&self, publication: Publication) -> ServiceFuture<'_, ServiceReply<()>> {
        self.inner.reply_attempted(publication)
    }
}
