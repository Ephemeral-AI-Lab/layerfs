//! External engine/Store boundaries; the receive worker running a request
//! awaits its ports.
use crate::{
    requests::Declined, BaseView, KernelDirectoryWindow, KernelMutationOutcome, KernelReadFailure,
    KernelReadOperation, KernelReadOutcome, KernelVisitRequest, KernelWindow, NameBytes,
    VisitFacts, WorkspaceError, WriteData,
};
use layerfs_overlay::{
    KernelCookieOffer, KernelDirectoryAttribute, KernelDirectoryAttributeCandidate,
    KernelDirectoryAttributeScope, KernelDirectoryRead, KernelMount, OverlayError, Publication,
};
use std::{
    error::Error,
    fmt,
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
};

pub type ServiceError = Box<dyn Error + Send + Sync>;
pub type ServiceFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, ServiceError>> + Send + 'a>>;

/// One mount's terminal stop, shared by its request owner, its requests and their
/// service ports. Only forced teardown sets it, once; nothing clears it. A
/// default fence is never stopped. It carries no request, job or lease.
///
/// The same shared record keeps the mount's bounded diagnostic of requests
/// whose base demand failed: a count, the first original cause and the most
/// recent one, in fixed slots. Recording stops nothing.
#[derive(Clone, Debug, Default)]
pub struct Fence(Arc<FenceState>);
#[derive(Debug, Default)]
struct FenceState {
    stopped: AtomicBool,
    terminal_replies: AtomicU64,
    failed_demands: Mutex<FailedDemands>,
}
/// A mount's failed base demands: how many were recorded, the original cause
/// of the first and of the most recent. Causes between the two are not kept
/// here. The drain receipt of the mount's connection carries this record.
#[derive(Clone, Debug, Default)]
pub struct FailedDemands {
    pub count: u64,
    pub first: Option<Arc<dyn Error + Send + Sync>>,
    pub latest: Option<Arc<dyn Error + Send + Sync>>,
}
/// A canonical base demand made for one request failed in the Store read
/// path: admission to a reader, or a read through the admitted view. It
/// carries the original cause from that request's demand scope. Only the
/// service adapter produces it, through [`Fence::failed_demand`], and never
/// for an owner job's failure, an uncertain outcome or a failed release. The
/// failure belongs to the request alone; it says nothing about the mount.
#[derive(Clone, Debug)]
pub struct BaseDemandFailed {
    cause: Arc<dyn Error + Send + Sync>,
}
impl BaseDemandFailed {
    pub fn cause(&self) -> &Arc<dyn Error + Send + Sync> {
        &self.cause
    }
}
impl fmt::Display for BaseDemandFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "canonical base demand failed: {}", self.cause)
    }
}
impl Error for BaseDemandFailed {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.cause.as_ref())
    }
}
impl Fence {
    /// For the service adapter: records one failed base demand in this
    /// mount's slot and returns the marker its request fails with. The marker
    /// has no other constructor, so none exists without its record.
    pub fn failed_demand(&self, cause: Arc<dyn Error + Send + Sync>) -> BaseDemandFailed {
        let mut record = self
            .0
            .failed_demands
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        record.count = record.count.saturating_add(1);
        // The first original cause is never replaced.
        record.first.get_or_insert_with(|| cause.clone());
        let earlier = record.latest.replace(cause.clone());
        drop(record);
        drop(earlier);
        BaseDemandFailed { cause }
    }
    /// Observation only; the slots are fixed and are never cleared.
    pub fn failed_demands(&self) -> FailedDemands {
        self.0
            .failed_demands
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }
    pub fn stopped(&self) -> bool {
        self.0.stopped.load(Ordering::Acquire)
    }
    /// Admitted requests that made their one terminal reply attempt because
    /// this fence refused them before an attempt.
    pub fn terminal_replies(&self) -> u64 {
        self.0.terminal_replies.load(Ordering::Acquire)
    }
    pub fn stop(&self) {
        self.0.stopped.store(true, Ordering::Release);
    }
    #[cfg(target_os = "linux")]
    pub fn replied(&self) {
        self.0.terminal_replies.fetch_add(1, Ordering::AcqRel);
    }
}
/// Whether a failed read or directory step is the engine's own answer that
/// the kernel named a serial the current view no longer has: an install
/// dropped it while the kernel still held it (a cwd, an open descriptor or a
/// cached inode). Only two shapes qualify: a reading visit whose job answered
/// `OverlayError::Stale` and rolled back, and the Workspace's `Stale` from the
/// window finished outside the owner. Both precede any publication and own
/// nothing in the engine, so the request alone answers ESTALE. No wrapper is
/// looked through: an uncertain, retained or owner failure that merely
/// carries a `Stale` cause is not stale.
pub fn stale(reason: &ServiceError) -> bool {
    let reason: &(dyn Error + 'static) = reason.as_ref();
    if let Some(failure) = reason.downcast_ref::<KernelReadFailure>() {
        return failure.original.decision.is_none()
            && matches!(failure.original.result, Err(OverlayError::Stale));
    }
    matches!(
        reason.downcast_ref::<WorkspaceError>(),
        Some(WorkspaceError::Overlay(OverlayError::Stale))
    )
}

/// A stopped fence refused this acquisition before any attempt: no job was
/// submitted and no provider demand was made. It is never the result of an
/// attempted operation.
#[derive(Clone, Copy, Debug)]
pub struct Fenced;
impl fmt::Display for Fenced {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("kernel mount stopped before the attempt")
    }
}
impl Error for Fenced {}

/// A projection and its original service receipt. Field order drops the
/// projection before its receipt. Keep this receipt through every consumer
/// sharing its original payload. Consuming a bounded response into independent
/// request-owned storage ends those consumers; Arc::clone alone does not. Copying
/// an engine token acquires no new lease and does not release its backed owner.
pub struct ServiceReply<T> {
    value: T,
    _completion: Arc<dyn Send + Sync>,
}
impl<T> ServiceReply<T> {
    pub fn new(value: T, completion: Arc<dyn Send + Sync>) -> Self {
        Self {
            value,
            _completion: completion,
        }
    }
    pub fn get(&self) -> &T {
        &self.value
    }
}
impl<T: Clone> ServiceReply<Arc<T>> {
    /// The projection as its request's own value; its receipt ends here.
    /// Copied only while another consumer still shares it.
    pub fn into_owned(self) -> T {
        Arc::unwrap_or_clone(self.value)
    }
}

/// One shared mounted Workspace; starting a request creates fresh failure
/// custody without provider I/O, a new cache or a whole-Workspace lock. The
/// request's services observe its mount's fence.
pub trait MountServices: Send + Sync {
    fn request(&self, fence: &Fence) -> Result<Arc<dyn RequestServices>, ServiceError>;
}
/// One kernel request's original operations. No concrete daemon command,
/// completion, registry or application configuration crosses this boundary.
///
/// Once the fence is stopped, every acquiring call returns [`Fenced`] before
/// its attempt, also from a wait it was already in: `observe_visit`,
/// `read_visit`, `mutate_visit`, `base`, `recognize`, `reserve_serial`,
/// `directory_visit`, `directory_attributes` and `publish_cookies`. A job
/// already submitted is awaited to its original
/// result. The disposal calls are never refused by the fence:
/// `reply_attempted`, `close_file`, `close_directory`, `forget`,
/// `forget_batch` and `release_mount`.
pub trait RequestServices: Send + Sync {
    /// READDIR's reading visit as one read-only owner job on the open
    /// directory `handle`: the position of the kernel `offset`, one window
    /// of current names (after `after` when it continues an earlier window
    /// of the same request) and the offsets the reply may hand out. When
    /// `attributes` is set (READDIRPLUS), the visit also answers what memory
    /// already holds of each entry's facts. It records nothing, so its
    /// request holds nothing afterwards.
    fn directory_visit(
        &self,
        mount: KernelMount,
        serial: u64,
        handle: u64,
        read: KernelDirectoryRead,
    ) -> ServiceFuture<'_, ServiceReply<Arc<KernelDirectoryWindow>>>;
    /// The accepted cold READDIRPLUS prefix's current inode overrides, read
    /// in one owner visit after releasing its Store reader.
    fn directory_attributes(
        &self,
        scope: KernelDirectoryAttributeScope,
        candidates: Vec<KernelDirectoryAttributeCandidate>,
    ) -> ServiceFuture<'_, ServiceReply<Vec<KernelDirectoryAttribute>>>;
    /// READDIR's publishing visit, before the reply is sent: exactly the
    /// names the reply buffer accepted become valid offsets, in one
    /// transaction behind the fence on the still open descriptor.
    fn publish_cookies(
        &self,
        offer: KernelCookieOffer,
        names: Vec<NameBytes>,
    ) -> ServiceFuture<'_, ServiceReply<()>>;
    /// RELEASEDIR as one owner job: the open descriptor is found and closed.
    fn close_directory(
        &self,
        mount: KernelMount,
        serial: u64,
        handle: u64,
    ) -> ServiceFuture<'_, ServiceReply<()>>;
    /// READ (through `handle`) or READLINK (no handle) as one read-only owner
    /// job: the window's local part and the base root the rest belongs to.
    /// It records nothing, so its request holds nothing afterwards.
    fn read_visit(
        &self,
        mount: KernelMount,
        serial: u64,
        handle: Option<u64>,
        offset: u64,
        length: u32,
    ) -> ServiceFuture<'_, ServiceReply<Arc<KernelWindow>>>;
    fn close_file(
        &self,
        mount: KernelMount,
        serial: u64,
        handle: u64,
    ) -> ServiceFuture<'_, ServiceReply<()>>;
    /// Original immutable-provider failure from this request's demand scope.
    fn provider_failure(&self) -> Result<Option<ServiceError>, ServiceError>;
    /// Classifies the failure of one canonical read made on a view from
    /// `base`. When this request's demand scope recorded the original
    /// provider failure the answer is a [`BaseDemandFailed`] carrying it;
    /// any other failure of that step is returned unchanged. No demand is
    /// made here and none is repeated.
    fn failed_base_read(&self, step: ServiceError) -> ServiceError;
    /// LOOKUP, GETATTR, OPEN of a regular file or OPENDIR as one owner job
    /// with no request source. An undecided outcome has changed nothing and
    /// holds nothing. A decided OPEN or OPENDIR recorded its descriptor for
    /// `request` in that job; no other operation uses `request`.
    fn observe_visit(
        &self,
        mount: KernelMount,
        request: u64,
        serial: u64,
        handle: Option<u64>,
        operation: KernelReadOperation,
        facts: Arc<VisitFacts>,
    ) -> ServiceFuture<'_, ServiceReply<Arc<KernelReadOutcome>>>;
    /// The Workspace's current base over an admitted Store reader, for the
    /// facts an undecided visit asked for and the inherited bytes of a read
    /// window. It acquires nothing in the owner.
    fn base(&self) -> ServiceFuture<'_, BaseView>;
    /// A kernel mutation as one owner job with no request source. An
    /// undecided outcome has changed nothing and holds nothing.
    fn mutate_visit(
        &self,
        request: KernelVisitRequest,
    ) -> ServiceFuture<'_, ServiceReply<Arc<KernelMutationOutcome>>>;
    /// What the bytes of a WRITE at `offset` of file `serial` establish
    /// about committed content, before the write's first owner visit: the
    /// same bytes, with claims where whole committed chunks were recognized
    /// in them. It reads no engine state and publishes nothing. Bytes that
    /// are not recognized, for whatever reason, are returned unclaimed.
    fn recognize(&self, serial: u64, offset: u64, data: WriteData) -> ServiceFuture<'_, WriteData>;
    fn forget(
        &self,
        mount: KernelMount,
        serial: u64,
        count: u64,
        lookup_owner: Option<u64>,
    ) -> ServiceFuture<'_, ServiceReply<()>>;
    /// Decrements a batch of lookup references in one service call.
    fn forget_batch(
        &self,
        mount: KernelMount,
        forgets: Vec<(u64, u64)>,
    ) -> ServiceFuture<'_, ServiceReply<()>>;
    /// Releases all open descriptors and lookup references of a mount together.
    fn release_mount(
        &self,
        mount: KernelMount,
        files: Vec<(u64, u64)>,
        directories: Vec<(u64, u64)>,
        lookups: Vec<(u64, u64)>,
    ) -> ServiceFuture<'_, ServiceReply<()>>;
    /// One unused inode serial for a creating mutation. Local while the bound
    /// Workspace's reserved range lasts; a refill is one bounded allocator
    /// write that never waits, and one call makes at most one. The inner error
    /// is that allocator's definite refusal with no local range, `Contended`
    /// or `NoSpace`: nothing was reserved and no mutation was attempted. An
    /// implementation may also refill early while a range lasts; an error from
    /// that attempt other than such a refusal is returned after its serial was
    /// taken.
    fn reserve_serial(&self) -> Result<Result<u64, Declined>, ServiceError>;
    /// Releases one publication ticket after its single reply attempt.
    fn reply_attempted(&self, publication: Publication) -> ServiceFuture<'_, ServiceReply<()>>;
}
