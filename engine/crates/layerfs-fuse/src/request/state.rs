//! Per-mount callback state, run by the mount's own receive workers.
use super::accounting::{Accounting, Disposal, Opcode};
use super::failure::{failed, KernelInput};
use super::reply::ReadReply;
use crate::{
    attributes::Identity,
    mount::Negotiation,
    session::{Deferred, Writeouts},
    DispatchError, MountRequests, Received, RequestFuture, RequestOwner,
};
use fuser::{Errno, INodeNo};
use layerfs_vfs::ports::mount::{Fence, MountServices};
use layerfs_vfs::KernelReadOperation;
use std::{
    io::Write,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, OnceLock,
    },
    time::Instant,
};

pub struct KernelFilesystem {
    pub(super) queue: MountRequests,
    /// The mount directory, which names the mount in the daemon's log.
    directory: PathBuf,
    /// The line for the failure that stopped this mount had its attempt.
    logged: AtomicBool,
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
        directory: PathBuf,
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
            directory,
            logged: AtomicBool::new(false),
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
    /// Admits one request. The first one refused after a failure stopped the
    /// mount writes that failure to stderr (`daemon.log`), in one attempt. Not
    /// written at the failure: a failing disk can hold the log too.
    pub(super) fn receive(&self) -> Result<Received, DispatchError> {
        let received = self.queue.receive();
        if received.is_err() && !self.logged.load(Ordering::Relaxed) {
            if let Some(cause) = self.queue.stopped_by() {
                if !self.logged.swap(true, Ordering::Relaxed) {
                    let directory = self.directory.display();
                    let line = format!("LAYERFS_MOUNT_STOPPED {directory}: {cause}");
                    let line = line.replace(char::is_control, " ") + "\n";
                    let _ = std::io::stderr().lock().write_all(line.as_bytes());
                }
            }
        }
        received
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
        let received = match self.receive() {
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
    /// Runs the request on this receive worker. A failure retains this exact
    /// future and reply.
    pub(super) fn serve(&self, permit: RequestOwner, future: RequestFuture) {
        // Counted before the first step, which may reply on this thread.
        self.accounting.disposed(Disposal::Served);
        // The owner polls the future to completion here; a pending request
        // parks this worker, and that wait is part of the served time.
        let started = Instant::now();
        let _ = permit.serve(future);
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
        match self.receive() {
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
        match self.receive() {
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
    pub(super) fn submit(
        &self,
        permit: RequestOwner,
        request: u64,
        protected: u64,
        handle: Option<u64>,
        operation: KernelReadOperation,
        reply: ReadReply,
    ) {
        let services = self.services.clone();
        let fence = self.fence.clone();
        let mount = self.queue.identity();
        let identity = self.identity;
        let accounting = self.accounting.clone();
        self.serve(
            permit,
            Box::pin(async move {
                let services = match services.request(&fence) {
                    Ok(services) => services,
                    Err(error) => {
                        let data = reply.data_input();
                        reply.error(Errno::EIO);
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
                reply
                    .serve(
                        services, fence, mount, request, protected, handle, operation, identity,
                        accounting,
                    )
                    .await
            }),
        );
    }
}
