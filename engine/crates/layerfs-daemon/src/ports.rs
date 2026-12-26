//! Async Fuse ports over typed Workspace calls and direct Store readers.
use layerfs_history::HistoryError;
use layerfs_overlay::{
    KernelCookieOffer, KernelDirectoryAttribute, KernelDirectoryAttributeCandidate,
    KernelDirectoryAttributeScope, KernelMount, Publication,
};
use layerfs_store_service::{
    store::{BoundWorkspace, PortError, ReadAdmissionError, RequestScope},
    OwnerError,
};
use layerfs_vfs::ports::mount::{
    BaseDemandFailed, Fence, Fenced, MountServices, RequestServices, ServiceError, ServiceFuture,
    ServiceReply,
};
use layerfs_vfs::requests::Declined;
use layerfs_vfs::{
    BaseView, JobOutcome, KernelDirectoryRead, KernelDirectoryWindow, KernelInput,
    KernelMutationOutcome, KernelReadOperation, KernelReadOutcome, KernelVisitRequest,
    KernelWindow, Position, Recognition, RecognizeWork, VisitFacts, WorkspaceError, WriteData,
    RECOGNIZE_BYTES,
};
use std::sync::Arc;

/// One request's scope and its mount's fence. The scope makes its Store
/// operation at the request's first Store read.
///
/// Every owner job runs in the call itself, on the calling thread: its future
/// only carries the answer.
///
/// The fence is consulted only before an attempt, at three kinds of point:
/// before an owner job; on entry to and on every poll of the wait for a Store
/// reader; and on entry to `reserve_serial`. A stopped fence there returns
/// `Fenced` and drops the unattempted wait. A job that was admitted always
/// returns its original result, and the disposal calls never consult the
/// fence: a stopped mount starts nothing new and still gives back what it
/// holds.
struct FilesystemPort(RequestScope, Fence);
/// A future that is the answer already.
fn ready<'a, T: Send + 'a>(answer: Result<T, ServiceError>) -> ServiceFuture<'a, T> {
    Box::pin(std::future::ready(answer))
}
/// A bound Workspace as one kernel mount's services.
pub struct Mounted(pub Arc<BoundWorkspace>);
impl MountServices for Mounted {
    #[cfg(all(target_os = "linux", feature = "smb-acl"))]
    fn smb_value(&self, serial: u64, dos: bool) -> Result<Option<Vec<u8>>, ServiceError> {
        let op = self.0.operation()?;
        let local = op.overlay().call(
            self.0.route(),
            layerfs_store_service::ServiceClass::General,
            None,
            move |db| db.smb_value(serial, dos, None),
        )?;
        if local.is_some() {
            return Ok(local);
        }
        Ok(op.workspace().base()?.smb_value(serial, dos)?)
    }
    #[cfg(windows)]
    fn windows_flags(&self, serial: u64) -> Result<u32, ServiceError> {
        let op = self.0.operation()?;
        let local = op.overlay().call(
            self.0.route(),
            layerfs_store_service::ServiceClass::General,
            None,
            move |db| db.windows_flags(serial, None),
        )?;
        if let Some(flags) = local {
            return Ok(flags);
        }
        Ok(op.workspace().base()?.windows_flags(serial)?)
    }
    #[cfg(windows)]
    fn windows_acl(&self, serial: u64) -> Result<Option<Vec<u8>>, ServiceError> {
        let op = self.0.operation()?;
        let local = op.overlay().call(
            self.0.route(),
            layerfs_store_service::ServiceClass::General,
            None,
            move |db| db.windows_acl(serial, None),
        )?;
        if local.is_some() {
            return Ok(local);
        }
        Ok(op.workspace().base()?.windows_acl(serial)?)
    }
    fn request(&self, fence: &Fence) -> Result<Arc<dyn RequestServices>, ServiceError> {
        request(&self.0, fence)
    }
}
/// One kernel request's services over `workspace`, under `fence`.
pub fn request(
    workspace: &Arc<BoundWorkspace>,
    fence: &Fence,
) -> Result<Arc<dyn RequestServices>, ServiceError> {
    Ok(Arc::new(FilesystemPort(
        RequestScope::new(workspace)?,
        fence.clone(),
    )))
}
impl FilesystemPort {
    fn fenced(&self, gated: bool) -> Result<(), ServiceError> {
        if gated && self.1.stopped() {
            Err(Box::new(Fenced))
        } else {
            Ok(())
        }
    }
    /// The Store's own answer to this request's read: a provider read
    /// failure, or no reader left to admit it. A poisoned lock, a table
    /// bound, a concurrent demand and the History allocator's write are not
    /// base reads of one request and stay as they are.
    fn scoped(cause: &PortError) -> bool {
        matches!(
            cause,
            PortError::Storage(_)
                | PortError::ReadAdmission(
                    ReadAdmissionError::NoReaders | ReadAdmissionError::Stopped
                )
        )
    }
    /// The original cause of a failed Store read made for this request:
    /// recorded in the mount's bounded slots and returned as the marker that
    /// ends this request alone. Any other cause is returned unchanged.
    fn demand(&self, cause: Arc<PortError>) -> ServiceError {
        if !Self::scoped(&cause) {
            return Box::new(cause);
        }
        let marker: BaseDemandFailed = self.1.failed_demand(cause);
        Box::new(marker)
    }
    fn call<T: Send + 'static>(
        &self,
        command: impl FnOnce(
            &layerfs_store_service::OwnerClient,
            layerfs_vfs::Route,
        ) -> Result<T, OwnerError>,
        gated: bool,
    ) -> ServiceFuture<'_, ServiceReply<T>> {
        ready(self.run(command, gated))
    }
    fn run<T>(
        &self,
        command: impl FnOnce(
            &layerfs_store_service::OwnerClient,
            layerfs_vfs::Route,
        ) -> Result<T, OwnerError>,
        gated: bool,
    ) -> Result<ServiceReply<T>, ServiceError> {
        self.fenced(gated)?;
        let value = command(self.0.overlay(), self.0.workspace().route())
            .map_err(|cause| Box::new(cause) as ServiceError)?;
        // Keep the Workspace backing alive through the reply attempt.
        Ok(ServiceReply::new(value, self.0.bound().clone()))
    }
}
impl RequestServices for FilesystemPort {
    fn directory_visit(
        &self,
        mount: KernelMount,
        serial: u64,
        handle: u64,
        read: KernelDirectoryRead,
    ) -> ServiceFuture<'_, ServiceReply<Arc<KernelDirectoryWindow>>> {
        // A stopped mount refuses before anything about the request is read.
        if let Err(fenced) = self.fenced(true) {
            return ready(Err(fenced));
        }
        let visit = self.0.workspace().kernel_directory_visit(
            self.0.resident(),
            mount,
            serial,
            handle,
            read,
        );
        match visit {
            Ok(visit) => self.call(
                move |job_client: &crate::OwnerClient, route| {
                    job_client.kernel_directory_visit(route, visit)
                },
                true,
            ),
            Err(error) => ready(Err(Box::new(error))),
        }
    }
    fn directory_attributes(
        &self,
        scope: KernelDirectoryAttributeScope,
        candidates: Vec<KernelDirectoryAttributeCandidate>,
    ) -> ServiceFuture<'_, ServiceReply<Vec<KernelDirectoryAttribute>>> {
        self.call(
            move |job_client: &crate::OwnerClient, route| {
                job_client.kernel_directory_attributes(route, scope, candidates)
            },
            true,
        )
    }
    fn publish_cookies(
        &self,
        offer: KernelCookieOffer,
        names: Vec<layerfs_vfs::NameBytes>,
    ) -> ServiceFuture<'_, ServiceReply<()>> {
        self.call(
            move |job_client: &crate::OwnerClient, route| {
                job_client.kernel_directory_publish(route, offer, names)
            },
            true,
        )
    }
    fn close_directory(
        &self,
        mount: KernelMount,
        serial: u64,
        handle: u64,
    ) -> ServiceFuture<'_, ServiceReply<()>> {
        self.call(
            move |job_client: &crate::OwnerClient, route| {
                job_client.kernel_directory_close(route, mount, serial, handle)
            },
            false,
        )
    }
    fn read_visit(
        &self,
        mount: KernelMount,
        serial: u64,
        handle: Option<u64>,
        offset: u64,
        length: u32,
    ) -> ServiceFuture<'_, ServiceReply<Arc<KernelWindow>>> {
        // A stopped mount refuses before anything about the request is read.
        if let Err(fenced) = self.fenced(true) {
            return ready(Err(fenced));
        }
        let visit = self.0.workspace().kernel_data_visit(
            self.0.resident(),
            mount,
            serial,
            handle,
            offset,
            length,
        );
        match visit {
            Ok(visit) => self.call(
                move |job_client: &crate::OwnerClient, route| {
                    job_client.kernel_read_visit(route, Box::new(visit))
                },
                true,
            ),
            Err(error) => ready(Err(Box::new(error))),
        }
    }
    fn close_file(
        &self,
        mount: KernelMount,
        serial: u64,
        handle: u64,
    ) -> ServiceFuture<'_, ServiceReply<()>> {
        self.call(
            move |job_client: &crate::OwnerClient, route| {
                job_client.kernel_close_file(route, mount, serial, handle)
            },
            false,
        )
    }
    fn provider_failure(&self) -> Result<Option<ServiceError>, ServiceError> {
        Ok(self
            .0
            .failure()?
            .map(|error| Box::new(error) as ServiceError))
    }
    /// Provider calls lock only this Workspace's already opened reader.
    fn base(&self) -> ServiceFuture<'_, BaseView> {
        Box::pin(async move {
            self.fenced(true)?;
            Ok(self.0.operation()?.workspace().base()?)
        })
    }
    fn failed_base_read(&self, step: ServiceError) -> ServiceError {
        // The canonical read ran in Fuse on the admitted view; whether the
        // provider failed is known only to this request's demand scope.
        match self.0.failure() {
            Ok(Some(cause)) if Self::scoped(&cause) => self.demand(cause),
            _ => step,
        }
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
        // A stopped mount refuses before anything about the request is read.
        if let Err(fenced) = self.fenced(true) {
            return ready(Err(fenced));
        }
        let (workspace, resident) = (self.0.workspace(), self.0.resident());
        let visit = match operation {
            KernelReadOperation::Open { writable, .. } => {
                workspace.kernel_open_visit(resident, mount, request, serial, writable, facts)
            }
            KernelReadOperation::Opendir { .. } => {
                workspace.kernel_opendir_visit(resident, mount, request, serial, facts)
            }
            operation => {
                workspace.kernel_read_visit(resident, mount, serial, handle, operation, facts)
            }
        };
        match visit {
            Ok(visit) => self.call(
                move |job_client: &crate::OwnerClient, route| {
                    job_client.kernel_observe_visit(route, Box::new(visit))
                },
                true,
            ),
            Err(error) => ready(Err(Box::new(error))),
        }
    }
    fn mutate_visit(
        &self,
        request: KernelVisitRequest,
    ) -> ServiceFuture<'_, ServiceReply<Arc<KernelMutationOutcome>>> {
        if let Err(fenced) = self.fenced(true) {
            return ready(Err(fenced));
        }
        // The bytes of an examined write, for the chunk it may have carried.
        // An appending write was not examined.
        let written = match &request.input {
            KernelInput::Write {
                position: Position::At(offset),
                data,
                cached: false,
            } if data.len() >= RECOGNIZE_BYTES => {
                Some((request.serial, (*offset, offset + data.len() as u64)))
            }
            _ => None,
        };
        let visit = self
            .0
            .workspace()
            .kernel_mutation_visit(self.0.resident(), request);
        let visit = match visit {
            Ok(visit) => Box::new(visit),
            Err(error) => return ready(Err(Box::new(error))),
        };
        let reply = self.run(
            move |job_client: &crate::OwnerClient, route| {
                job_client.kernel_mutate_visit(route, visit)
            },
            true,
        );
        if let (Some((serial, range)), Ok(reply)) = (written, &reply) {
            if let Ok(JobOutcome::Applied { publication, .. }) = &reply.get().result {
                let route = self.0.workspace().route();
                let slots = self.0.recognizer();
                slots.published(route, serial, range, publication.revision());
            }
        }
        ready(reply)
    }
    /// No SQL and no owner turn: the write's bytes, mapping pages of the
    /// file's committed content and one slot of the Store's fixed table.
    fn recognize(&self, serial: u64, offset: u64, data: WriteData) -> ServiceFuture<'_, WriteData> {
        Box::pin(async move {
            if data.len() < RECOGNIZE_BYTES {
                return Ok(data);
            }
            self.fenced(true)?;
            let Ok(base) = self.0.workspace().base() else {
                return Ok(data);
            };
            let (slots, route) = (self.0.recognizer(), self.0.workspace().route());
            let (mut run, mut work) = (slots.take(route, serial), RecognizeWork::default());
            if !run.wants(&base, data.len()) {
                slots.put(route, serial, run, &work);
                return Ok(data);
            }
            // Runs synchronously on the caller's thread, outside the owner job
            // and without SQL.
            let resident = base.with_client(self.0.resident());
            let mut outcome = run.recognize(&resident, serial, offset, &data, &mut work);
            if outcome == Recognition::NeedsBase {
                outcome = match self.fenced(true).and_then(|()| Ok(self.0.operation()?)) {
                    Ok(operation) => {
                        let admitted = base.with_client(operation.ports().fresh().client());
                        run.recognize(&admitted, serial, offset, &data, &mut work)
                    }
                    Err(refused) => {
                        slots.put(route, serial, run, &work);
                        return Err(refused);
                    }
                };
            }
            slots.put(route, serial, run, &work);
            Ok(match outcome {
                Recognition::Decided(Some(claims)) => data.claimed(claims),
                _ => data,
            })
        })
    }
    fn forget(
        &self,
        mount: KernelMount,
        serial: u64,
        count: u64,
        lookup_owner: Option<u64>,
    ) -> ServiceFuture<'_, ServiceReply<()>> {
        self.call(
            move |job_client: &crate::OwnerClient, route| {
                job_client.kernel_forget_owner(route, mount, serial, count, lookup_owner)
            },
            false,
        )
    }
    fn reserve_serial(&self) -> Result<Result<u64, Declined>, ServiceError> {
        self.fenced(true)?;
        match self.0.take_serial() {
            Ok((serial, None)) => Ok(Ok(serial)),
            // A refused early refill reserved nothing and is not asked
            // again: this create keeps the serial it took.
            Ok((serial, Some(early))) if refill_refused(&early).is_some() => Ok(Ok(serial)),
            // Any other early failure is this create's original error; its
            // serial is spent. As on the exhausted path, the request service
            // retains it and the mount then serves nothing further.
            Ok((_, Some(early))) => Err(Box::new(early)),
            Err(error) => match refill_refused(&error) {
                Some(declined) => Ok(Err(declined)),
                None => Err(Box::new(error)),
            },
        }
    }
    /// The attempt is one short job of this thread with no SQL; the last
    /// attempt wakes a Capture waiting on the same Workspace lock.
    fn reply_attempted(&self, publication: Publication) -> ServiceFuture<'_, ServiceReply<()>> {
        let settled = if publication.engine() == self.0.workspace().route().engine() {
            self.0.overlay().reply_attempted(publication)
        } else {
            Err(OwnerError::Overlay(layerfs_overlay::OverlayError::Stale))
        };
        ready(match settled {
            Ok(()) => Ok(ServiceReply::new((), self.0.bound().clone())),
            Err(error) => Err(Box::new(error)),
        })
    }
}
/// A refill's definite refusal, after which nothing is reserved; any other
/// failure is `None`.
///
/// `Busy` at the refill's one BEGIN: admission itself queues the refill with
/// no time limit (#352 F-040); only a writer outside the cooperative lock can
/// still refuse it this way. `Capacity`: the Store was full, or has no serial
/// left, and the write was rolled back. A rollback that failed is
/// `UnknownOutcome` instead.
fn refill_refused(error: &WorkspaceError) -> Option<Declined> {
    let WorkspaceError::Service(error) = error else {
        return None;
    };
    match error.downcast_ref::<Arc<PortError>>()?.as_ref() {
        PortError::History(HistoryError::Busy) => Some(Declined::Contended),
        PortError::History(HistoryError::Capacity(_)) => Some(Declined::NoSpace),
        _ => None,
    }
}
