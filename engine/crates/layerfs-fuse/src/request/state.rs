//! Per-mount callback state; the request worker pool remains daemon-wide.
use super::accounting::{Accounting, Disposal, Opcode};
use super::failure::{failed, KernelInput};
use super::reply::ReadReply;
use crate::{
    attributes::Identity,
    mount::Negotiation,
    session::{Deferred, Writeouts},
    DispatchError, MountRequests, RequestFuture, RequestOwner,
};
use fuser::{Errno, INodeNo};
use layerfs_vfs::ports::mount::{Fence, MountServices};
use layerfs_vfs::{requests::ReadDataInput, KernelReadOperation};
use std::{
    future::Future,
    sync::{Arc, Mutex, OnceLock},
    time::Instant,
};

/// One request's reply while its future runs. The future sends it through
/// the slot; a poll that unwinds leaves it there for the panic hook, which
/// answers `EIO` with it once.
pub(super) struct ReplySlot<R>(Arc<Mutex<Option<R>>>);
impl<R> Clone for ReplySlot<R> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}
impl<R> ReplySlot<R> {
    fn new(reply: R) -> Self {
        Self(Arc::new(Mutex::new(Some(reply))))
    }
    /// Takes the reply for its one attempt; `None` once it was taken.
    pub fn take(&self) -> Option<R> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
    /// Reads or composes through the reply without taking it.
    pub fn with_mut<T>(&self, through: impl FnOnce(&mut R) -> T) -> Option<T> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
            .map(through)
    }
}

pub struct KernelFilesystem {
    pub(super) queue: MountRequests,
    /// The mount's terminal stop, handed to every request's services.
    pub(super) fence: Fence,
    pub(super) services: Arc<dyn MountServices>,
    pub(super) identity: Identity,
    pub(super) negotiation: Arc<OnceLock<Negotiation>>,
    pub(super) accounting: Arc<Accounting>,
    /// Page invalidations a WRITE reply owes, sent after it.
    pub(super) deferred: Deferred,
    /// The mount negotiates the kernel writeback cache: every WRITE is a
    /// write-out of cached pages at the kernel's offset.
    pub(super) writeback: bool,
    /// Write-out WRITEs this mount refused, by serial; writeback only.
    pub(super) writeouts: Writeouts,
}
impl KernelFilesystem {
    pub fn new(
        queue: MountRequests,
        services: Arc<dyn MountServices>,
        identity: Identity,
        writeback: bool,
    ) -> Result<Self, DispatchError> {
        if identity.root != queue.identity().root_serial() {
            return Err(DispatchError::Stale);
        }
        Ok(Self {
            fence: queue.fence(),
            queue,
            services,
            identity,
            negotiation: Arc::new(OnceLock::new()),
            accounting: Arc::new(Accounting::default()),
            deferred: Deferred::default(),
            writeback,
            writeouts: Writeouts::default(),
        })
    }
    pub fn negotiation(&self) -> Arc<OnceLock<Negotiation>> {
        self.negotiation.clone()
    }
    pub(crate) fn deferred(&self) -> Deferred {
        self.deferred.clone()
    }
    pub(crate) fn writeouts(&self) -> Writeouts {
        self.writeouts.clone()
    }
    pub fn accounting(&self) -> Arc<Accounting> {
        self.accounting.clone()
    }
    pub(super) fn receive_request(
        &self,
        opcode: Opcode,
        reply: ReadReply,
        bytes: usize,
    ) -> Option<(RequestOwner, ReadReply)> {
        self.receive_reply(opcode, bytes, reply, ReadReply::error)
    }
    /// Receiving never waits: a receive worker runs its request itself. A
    /// refusal makes exactly one error attempt on the still-borrowed reply.
    pub(super) fn receive_reply<R>(
        &self,
        opcode: Opcode,
        bytes: usize,
        reply: R,
        error: fn(R, Errno),
    ) -> Option<(RequestOwner, R)> {
        self.accounting.opcode(opcode);
        let received = match self.queue.receive() {
            Ok(received) => received,
            Err(_) => {
                error(reply, Errno::EIO);
                self.accounting.disposed(Disposal::Terminal);
                return None;
            }
        };
        match received.request(bytes) {
            Ok(permit) => Some((permit, reply)),
            Err(failure) => {
                error(reply, Errno::ENOTCONN);
                self.accounting.disposed(Disposal::Terminal);
                drop(failure);
                None
            }
        }
    }
    /// A request with no kernel reply (FORGET): a retained or panicked poll
    /// is told to the mount only.
    pub(super) fn serve_no_reply<F>(&self, permit: RequestOwner, make_future: impl FnOnce() -> F)
    where
        F: Future<Output = crate::RequestDisposition> + Send + 'static,
    {
        let services = Arc::clone(&self.services);
        self.served(
            permit,
            Box::pin(make_future()),
            || {},
            move || services.request_retained(),
        );
    }
    /// A request with one pinned reply. Its future holds the reply in the
    /// slot across every await and sends it before it releases anything. A
    /// poll that unwinds leaves the reply in the slot: it is answered `EIO`
    /// once through `send_eio`, after the mount is told. The mount is told
    /// while the request still holds its receive unit, so no drain observes
    /// the mount idle before that reply is written.
    pub(super) fn serve_reply<R, F>(
        &self,
        permit: RequestOwner,
        reply: R,
        send_eio: fn(R, Errno),
        make_future: impl FnOnce(ReplySlot<R>) -> F,
    ) where
        R: Send + 'static,
        F: Future<Output = crate::RequestDisposition> + Send + 'static,
    {
        let slot = ReplySlot::new(reply);
        let panic_slot = slot.clone();
        let services = Arc::clone(&self.services);
        self.served(
            permit,
            Box::pin(make_future(slot)),
            move || {
                if let Some(reply) = panic_slot.take() {
                    send_eio(reply, Errno::EIO);
                }
            },
            move || services.request_retained(),
        );
    }
    /// Runs the request on this receive worker. A failure retains this exact
    /// future and reply.
    fn served(
        &self,
        permit: RequestOwner,
        future: RequestFuture,
        on_panic: impl FnOnce(),
        on_retained: impl FnOnce(),
    ) {
        // Counted before the first step, which may reply on this thread.
        self.accounting.disposed(Disposal::Served);
        // The owner polls the future to completion here; a pending request
        // parks this worker, and that wait is part of the served time.
        let started = Instant::now();
        let _ = permit.serve_with(future, on_panic, on_retained);
        self.accounting.served_ns(started.elapsed());
    }
    /// A received unit decided on the loop before any request runs.
    pub(super) fn serial<R>(
        &self,
        inode: INodeNo,
        reply: R,
        error: fn(R, Errno),
    ) -> Option<(u64, R)> {
        match self.identity.serial(inode) {
            Ok(serial) => Some((serial, reply)),
            Err(errno) => {
                self.refused(reply, error, errno);
                None
            }
        }
    }
    pub(super) fn refused<R>(&self, reply: R, error: fn(R, Errno), errno: Errno) {
        error(reply, errno);
        self.accounting.disposed(Disposal::Refused);
    }
    /// Complete inline reply with no engine job; holds one receive unit only.
    pub(super) fn inline<R>(
        &self,
        opcode: Opcode,
        reply: R,
        error: fn(R, Errno),
        respond: impl FnOnce(R),
    ) {
        self.accounting.opcode(opcode);
        match self.queue.receive() {
            Ok(received) => {
                respond(reply);
                self.accounting.disposed(Disposal::Inline);
                drop(received);
            }
            Err(_) => {
                error(reply, Errno::EIO);
                self.accounting.disposed(Disposal::Terminal);
            }
        }
    }
    /// Declared refusal: one explicit errno, never the library's default path.
    pub(super) fn refuse<R>(&self, opcode: Opcode, reply: R, error: fn(R, Errno), errno: Errno) {
        self.accounting.opcode(opcode);
        match self.queue.receive() {
            Ok(received) => {
                self.refused(reply, error, errno);
                drop(received);
            }
            Err(_) => {
                error(reply, Errno::EIO);
                self.accounting.disposed(Disposal::Terminal);
            }
        }
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) fn submit(
        &self,
        permit: RequestOwner,
        request: u64,
        protected: u64,
        handle: Option<u64>,
        operation: KernelReadOperation,
        data: Option<ReadDataInput>,
        reply: ReadReply,
    ) {
        let services = self.services.clone();
        let fence = self.fence.clone();
        let mount = self.queue.identity();
        let identity = self.identity;
        let accounting = self.accounting.clone();
        self.serve_reply(permit, reply, ReadReply::error, move |slot| async move {
            let services = match services.request(&fence) {
                Ok(services) => services,
                Err(error) => {
                    if let Some(reply) = slot.take() {
                        reply.error(Errno::EIO);
                    }
                    return failed(
                        request,
                        mount,
                        KernelInput::Read {
                            protected,
                            handle,
                            operation,
                            data,
                        },
                        error,
                    );
                }
            };
            ReadReply::serve(
                slot, services, fence, mount, request, protected, handle, operation, data,
                identity, accounting,
            )
            .await
        });
    }
}
