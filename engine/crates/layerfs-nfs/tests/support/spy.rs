//! A wrapper of the rig's request ports that watches the publication
//! ticket contract from outside the export: every `reply_attempted` waits
//! until the test's client has received the reply of the call that made the
//! publication,
//! and records whether that happened (a release before the reply reached the
//! wire would wait forever on a synchronous client, so it times out and is
//! counted as a violation). It can also refuse serial reservations, as a
//! contended allocator does, fail a mutating visit with an ordinary error,
//! and make a step panic where the export must contain it: before a WRITE
//! window's visit, at the release of the ticket of a call already answered,
//! or when the mount is told of a retained request.
use super::client::Wire;
use layerfs_overlay::{KernelCookieOffer, KernelMount, Publication};
use layerfs_vfs::ports::mount::{
    MountServices, RequestServices, ServiceError, ServiceFuture, ServiceReply,
};
use layerfs_vfs::{
    BaseView, KernelDirectoryWindow, KernelMutationOutcome, KernelReadDecision,
    KernelReadOperation, KernelReadOutcome, KernelVisitRequest, KernelWindow, Position, VisitFacts,
    WriteData,
};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    time::Duration,
};

/// What the spy saw.
#[derive(Default)]
pub struct Watch {
    pub wire: Arc<Wire>,
    /// Releases made after the reply was received, and before it.
    pub released_after: AtomicU64,
    pub released_before: AtomicU64,
    /// Publishing visits (`Applied` outcomes) and reservations refused.
    pub published: AtomicU64,
    /// Reservations still to refuse.
    pub refuse_serials: AtomicU64,
    pub refused: AtomicU64,
    pub log: Mutex<Vec<String>>,
    /// Each publication and the call count when it was made: the client was
    /// then waiting for exactly that call's reply.
    pub owed: Mutex<Vec<(Publication, u64)>>,
    /// Each engine read window the export asked for: offset and length. One
    /// call may fill its whole transfer from several of them.
    pub reads: Mutex<Vec<(u64, u32)>>,
    /// Owner read visits (`observe_visit`): the jobs a LOOKUP, GETATTR or
    /// OPEN spends. One LOOKUP spends exactly one.
    pub visits: AtomicU64,
    /// One GETATTR whose decided owner answer should wait before the export sees it.
    pub pause_getattr: Mutex<Option<PauseGetattr>>,
    pub pause_read: Mutex<Option<PauseRead>>,
    pub pause_mutation: Mutex<Option<PauseMutation>>,
    /// Holds the release of the next ticket after the client's reply was
    /// seen, until told to go on.
    pub pause_reply: Mutex<Option<PauseMutation>>,
    pub obscure_file_close: AtomicBool,
    pub file_closes: Mutex<Vec<u64>>,
    /// Store readers a request took for a base demand: at most one per reply,
    /// never one per listed name.
    pub bases: AtomicU64,
    pub directory_visits: AtomicU64,
    pub directory_attributes: AtomicU64,
    pub cookie_publishes: AtomicU64,
    /// Makes the release of a ticket panic once the client's reply was seen.
    pub panic_reply_attempted: AtomicBool,
    /// Makes the mount's `request_retained` panic the next times it runs.
    pub panic_request_retained: AtomicU64,
    /// Mutating visits still to fail with an ordinary error before their
    /// owner job, as a request alone fails.
    pub fail_mutations: AtomicU64,
    /// Makes `close_file` panic on the next call (e.g. during `Kernel::release`).
    pub panic_file_close: AtomicBool,
    /// A WRITE window starting at this offset panics before its visit. The
    /// slot empties itself first.
    pub panic_write_at: Mutex<Option<u64>>,
    /// Calls sent and replies received when each retained request was reported.
    pub retained_notified: Mutex<Vec<(u64, u64)>>,
}
pub struct PauseGetattr {
    pub serial: u64,
    pub observed: mpsc::Sender<()>,
    pub resume: mpsc::Receiver<()>,
}
pub struct PauseRead {
    pub entered: mpsc::Sender<u64>,
    pub proceed: mpsc::Receiver<()>,
}
pub struct PauseMutation {
    pub entered: mpsc::Sender<()>,
    pub proceed: mpsc::Receiver<()>,
}
pub struct Spy {
    pub inner: Arc<dyn MountServices>,
    pub watch: Arc<Watch>,
}
impl MountServices for Spy {
    fn request(
        &self,
        fence: &layerfs_vfs::ports::mount::Fence,
    ) -> Result<Arc<dyn RequestServices>, ServiceError> {
        Ok(Arc::new(Request {
            inner: self.inner.request(fence)?,
            watch: self.watch.clone(),
        }))
    }
    fn request_retained(&self) {
        let counts = *self.watch.wire.counts.lock().unwrap();
        self.watch.retained_notified.lock().unwrap().push(counts);
        self.still_retained();
        self.inner.request_retained();
    }
}
impl Spy {
    /// Panics once the test asked for a panicking `request_retained`.
    fn still_retained(&self) {
        if self
            .watch
            .panic_request_retained
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |left| {
                left.checked_sub(1)
            })
            .is_ok()
        {
            panic!("injected request_retained panic");
        }
    }
}
struct Request {
    inner: Arc<dyn RequestServices>,
    watch: Arc<Watch>,
}
impl RequestServices for Request {
    fn directory_visit(
        &self,
        mount: KernelMount,
        serial: u64,
        handle: u64,
        offset: u64,
        after: Option<Vec<u8>>,
        attributes: bool,
    ) -> ServiceFuture<'_, ServiceReply<Arc<KernelDirectoryWindow>>> {
        self.watch.directory_visits.fetch_add(1, Ordering::Relaxed);
        self.inner
            .directory_visit(mount, serial, handle, offset, after, attributes)
    }
    fn directory_attributes(
        &self,
        scope: layerfs_overlay::KernelDirectoryAttributeScope,
        candidates: Vec<layerfs_overlay::KernelDirectoryAttributeCandidate>,
    ) -> ServiceFuture<'_, ServiceReply<Vec<layerfs_overlay::KernelDirectoryAttribute>>> {
        self.watch
            .directory_attributes
            .fetch_add(1, Ordering::Relaxed);
        self.inner.directory_attributes(scope, candidates)
    }
    fn publish_cookies(
        &self,
        offer: KernelCookieOffer,
        names: Vec<Vec<u8>>,
    ) -> ServiceFuture<'_, ServiceReply<()>> {
        self.watch.cookie_publishes.fetch_add(1, Ordering::Relaxed);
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
        self.watch.reads.lock().unwrap().push((offset, length));
        let pause = self.watch.pause_read.lock().unwrap().take();
        if let Some(pause) = pause {
            pause.entered.send(handle.unwrap()).unwrap();
            pause.proceed.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        self.inner.read_visit(mount, serial, handle, offset, length)
    }
    fn close_file(
        &self,
        mount: KernelMount,
        serial: u64,
        handle: u64,
    ) -> ServiceFuture<'_, ServiceReply<()>> {
        self.watch.file_closes.lock().unwrap().push(handle);
        if self.watch.panic_file_close.swap(false, Ordering::AcqRel) {
            panic!("spy: injected close_file panic");
        }
        let future = self.inner.close_file(mount, serial, handle);
        if !self.watch.obscure_file_close.swap(false, Ordering::Relaxed) {
            return future;
        }
        Box::pin(async move {
            // The engine closes the file, but the caller cannot certify the
            // outcome. This also lets the fixture revoke the mount cleanly.
            drop(future.await?);
            Err(Box::new(std::io::Error::other("injected uncertain close")) as ServiceError)
        })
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
        self.watch.visits.fetch_add(1, Ordering::AcqRel);
        let getattr = matches!(operation, KernelReadOperation::Getattr { .. });
        let future = self
            .inner
            .observe_visit(mount, request, serial, handle, operation, facts);
        if !getattr {
            return future;
        }
        Box::pin(async move {
            let reply = future.await?;
            if matches!(&reply.get().decision, Some(KernelReadDecision::Value(_))) {
                let pause = {
                    let mut slot = self.watch.pause_getattr.lock().unwrap();
                    if slot.as_ref().is_some_and(|pause| pause.serial == serial) {
                        slot.take()
                    } else {
                        None
                    }
                };
                if let Some(pause) = pause {
                    pause.observed.send(()).unwrap();
                    pause.resume.recv_timeout(Duration::from_secs(5)).unwrap();
                }
            }
            Ok(reply)
        })
    }
    fn base(&self) -> ServiceFuture<'_, BaseView> {
        self.watch.bases.fetch_add(1, Ordering::AcqRel);
        self.inner.base()
    }
    fn mutate_visit(
        &self,
        request: KernelVisitRequest,
    ) -> ServiceFuture<'_, ServiceReply<Arc<KernelMutationOutcome>>> {
        let watch = self.watch.clone();
        if let layerfs_vfs::KernelInput::Write {
            position: Position::At(offset),
            ..
        } = &request.input
        {
            let mut slot = watch.panic_write_at.lock().unwrap();
            if *slot == Some(*offset) {
                *slot = None;
                drop(slot);
                panic!("injected mutate_visit write panic at offset {offset}");
            }
        }
        let pause = watch.pause_mutation.lock().unwrap().take();
        if let Some(pause) = pause {
            pause.entered.send(()).unwrap();
            pause.proceed.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        let failed = watch
            .fail_mutations
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |left| {
                left.checked_sub(1)
            })
            .is_ok();
        if failed {
            return Box::pin(std::future::ready(Err(Box::new(std::io::Error::other(
                "injected ordinary mutate_visit failure",
            )) as ServiceError)));
        }
        let future = self.inner.mutate_visit(request);
        Box::pin(async move {
            let reply = future.await?;
            if let Ok(layerfs_vfs::JobOutcome::Applied { publication, .. }) = &reply.get().result {
                watch.published.fetch_add(1, Ordering::AcqRel);
                let sent = watch.wire.counts.lock().unwrap().0;
                watch.owed.lock().unwrap().push((*publication, sent));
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
        let refuse = self
            .watch
            .refuse_serials
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |left| {
                left.checked_sub(1)
            })
            .is_ok();
        if refuse {
            self.watch.refused.fetch_add(1, Ordering::AcqRel);
            return Ok(None);
        }
        self.inner.reserve_serial()
    }
    fn reply_attempted(&self, publication: Publication) -> ServiceFuture<'_, ServiceReply<()>> {
        let wire = &self.watch.wire;
        let owed = {
            let mut owed = self.watch.owed.lock().unwrap();
            let at = owed.iter().position(|(made, _)| *made == publication);
            at.map_or(u64::MAX, |at| owed.remove(at).1)
        };
        let counts = wire.counts.lock().unwrap();
        // The reply of the call that published this ticket must reach the
        // client before the release, whatever the client sends next.
        let (counts, timeout) = wire
            .changed
            .wait_timeout_while(counts, Duration::from_secs(5), |(_, received)| {
                *received < owed
            })
            .unwrap();
        let (sent, received) = *counts;
        drop(counts);
        if timeout.timed_out() {
            self.watch.released_before.fetch_add(1, Ordering::AcqRel);
            self.watch.log.lock().unwrap().push(format!(
                "released before reply: sent {sent} received {received}"
            ));
        } else {
            self.watch.released_after.fetch_add(1, Ordering::AcqRel);
        }
        let pause = self.watch.pause_reply.lock().unwrap().take();
        if let Some(pause) = pause {
            pause.entered.send(()).unwrap();
            pause.proceed.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        if self
            .watch
            .panic_reply_attempted
            .swap(false, Ordering::AcqRel)
        {
            panic!("injected reply_attempted panic");
        }
        self.inner.reply_attempted(publication)
    }
}
