//! A wrapper of the rig's request ports that watches the publication
//! ticket contract from outside the export: every `reply_attempted` waits
//! until the test's client has received the reply of the call that made the
//! publication,
//! and records whether that happened (a release before the reply reached the
//! wire would wait forever on a synchronous client, so it times out and is
//! counted as a violation). It can also refuse serial reservations, as a
//! contended allocator does.
use super::client::Wire;
use layerfs_overlay::{KernelCookieOffer, KernelMount, Publication};
use layerfs_vfs::ports::mount::{
    MountServices, RequestServices, ServiceError, ServiceFuture, ServiceReply,
};
use layerfs_vfs::{
    BaseView, KernelDirectoryWindow, KernelMutationOutcome, KernelReadDecision,
    KernelReadOperation, KernelReadOutcome, KernelVisitRequest, KernelWindow, VisitFacts,
    WriteData,
};
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    time::Duration,
};

pub type ReadError = fn() -> ServiceError;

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
    /// One LOOKUP whose decided owner answer should wait before the export sees it.
    pub pause_lookup: Mutex<Option<PauseLookup>>,
    pub pause_read: Mutex<Option<PauseRead>>,
    pub pause_mutation: Mutex<Option<PauseMutation>>,
    /// One directory window that, once read, waits before the export sees it.
    pub pause_directory: Mutex<Option<PauseMutation>>,
    pub obscure_file_close: AtomicBool,
    pub panic_next_read: AtomicBool,
    pub fail_reads: Mutex<VecDeque<Option<ReadError>>>,
    pub file_closes: Mutex<Vec<u64>>,
    /// Store readers a request took for a base demand: at most one per reply,
    /// never one per listed name.
    pub bases: AtomicU64,
    pub directory_visits: AtomicU64,
    pub directory_attributes: AtomicU64,
    pub cookie_publishes: AtomicU64,
    pub forgets: AtomicU64,
    pub forget_batches: Mutex<Vec<Vec<(u64, u64)>>>,
}
pub struct PauseGetattr {
    pub serial: u64,
    pub observed: mpsc::Sender<()>,
    pub resume: mpsc::Receiver<()>,
}
pub struct PauseLookup {
    pub name: Vec<u8>,
    pub entered: mpsc::Sender<Option<u64>>,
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
        let pause = self.watch.pause_directory.lock().unwrap().take();
        let future = self
            .inner
            .directory_visit(mount, serial, handle, offset, after, attributes);
        Box::pin(async move {
            let window = future.await?;
            if let Some(pause) = pause {
                pause.entered.send(()).unwrap();
                pause.proceed.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            Ok(window)
        })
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
        if self.watch.panic_next_read.swap(false, Ordering::AcqRel) {
            panic!("injected read_visit panic");
        }
        self.watch.reads.lock().unwrap().push((offset, length));
        if let Some(Some(make_err)) = self.watch.fail_reads.lock().unwrap().pop_front() {
            return Box::pin(async move { Err(make_err()) });
        }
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
        let lookup_match = match &operation {
            KernelReadOperation::Lookup { name, held, .. } => {
                Some((name.as_bytes().to_vec(), *held))
            }
            _ => None,
        };
        let future = self
            .inner
            .observe_visit(mount, request, serial, handle, operation, facts);
        if !getattr && lookup_match.is_none() {
            return future;
        }
        Box::pin(async move {
            let reply = future.await?;
            if matches!(&reply.get().decision, Some(KernelReadDecision::Value(_))) {
                if getattr {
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
                } else if let Some((name, held)) = lookup_match {
                    let pause = {
                        let mut slot = self.watch.pause_lookup.lock().unwrap();
                        if slot.as_ref().is_some_and(|pause| pause.name == name) {
                            slot.take()
                        } else {
                            None
                        }
                    };
                    if let Some(pause) = pause {
                        pause.entered.send(held).unwrap();
                        pause.resume.recv_timeout(Duration::from_secs(5)).unwrap();
                    }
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
        let pause = watch.pause_mutation.lock().unwrap().take();
        if let Some(pause) = pause {
            pause.entered.send(()).unwrap();
            pause.proceed.recv_timeout(Duration::from_secs(5)).unwrap();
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
        self.watch.forgets.fetch_add(1, Ordering::Relaxed);
        self.inner.forget(mount, serial, count, lookup_owner)
    }
    fn forget_batch(
        &self,
        mount: KernelMount,
        forgets: Vec<(u64, u64)>,
    ) -> ServiceFuture<'_, ServiceReply<()>> {
        self.watch
            .forget_batches
            .lock()
            .unwrap()
            .push(forgets.clone());
        self.inner.forget_batch(mount, forgets)
    }
    fn release_mount(
        &self,
        mount: KernelMount,
        files: Vec<(u64, u64)>,
        directories: Vec<(u64, u64)>,
        lookups: Vec<(u64, u64)>,
    ) -> ServiceFuture<'_, ServiceReply<()>> {
        self.inner.release_mount(mount, files, directories, lookups)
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
        self.inner.reply_attempted(publication)
    }
}
