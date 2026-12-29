//! Windows TCP admission and retirement. Each probe is nonblocking.
//! Only the connection table protects accept, initialization and publication.
//! Filesystem workers never take this lock.
use super::{
    give_way, Connection, Lifecycle, Released, Server, Shared, CONNECTIONS_HELD, PAUSE, WAKE_PAUSE,
};
use std::{
    fmt, io,
    net::{Shutdown, SocketAddr, TcpListener},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, TryLockError,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Only a successful seal can close admission without starting teardown.
/// An interrupted client leaves its kernel with the retained evidence.
#[derive(Default)]
pub(super) struct Admission {
    peers: Mutex<Vec<Connection>>,
    mapper: Mutex<Option<crate::discovery::Mapper>>,
    sealed: AtomicBool,
    pub(super) interrupted: AtomicBool,
}
impl Shared {
    fn stop_discovery(&self) -> io::Result<()> {
        let mapper = self
            .admission
            .mapper
            .lock()
            .map_err(|_| io::Error::other("NFS discovery state unavailable"))?
            .take();
        if let Some(mut mapper) = mapper {
            mapper.shutdown()?;
        }
        Ok(())
    }

    fn healthy(&self, life: &Lifecycle) -> bool {
        !self.stopping.load(Ordering::Acquire)
            && !self.admission.sealed.load(Ordering::Acquire)
            && !self.worker_failed.load(Ordering::Acquire)
            && !self.kernel.fence.stopped()
            && life
                .accept
                .as_ref()
                .is_some_and(|thread| !thread.is_finished())
            && self
                .admission
                .mapper
                .lock()
                .is_ok_and(|mapper| mapper.as_ref().is_none_or(|active| active.check().is_ok()))
    }

    pub(super) fn has_granted(&self) -> bool {
        self.mount_replies.load(Ordering::Acquire) != 0
    }
}

pub(super) fn accept_loop(listener: TcpListener, shared: &Arc<Shared>) -> Option<Released> {
    while !shared.stopping.load(Ordering::Acquire) {
        let result = {
            let Ok(mut peers) = shared.admission.peers.lock() else {
                shared.worker_failed.store(true, Ordering::Release);
                break;
            };
            if shared.stopping.load(Ordering::Acquire) {
                break;
            }
            if shared.admission.sealed.load(Ordering::Acquire) {
                Ok(false)
            } else {
                accept_one(&listener, shared, &mut peers)
            }
        };
        match result {
            Ok(true) => {}
            Ok(false) => thread::park_timeout(Duration::from_millis(4)),
            Err(_) => thread::park_timeout(PAUSE),
        }
    }
    drop(listener);
    let discovery = shared.stop_discovery();
    shared.exited.store(true, Ordering::Release);
    // Wake even a worker admitted just as an unconfirmed controller left.
    // In that case no join or kernel release may be inferred from shutdown.
    let peers = {
        let mut table = shared
            .admission
            .peers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for peer in table.iter() {
            drop(peer.control.shutdown(Shutdown::Both));
            peer.thread.thread().unpark();
        }
        if !shared.stopping.load(Ordering::Acquire)
            || shared.admission.interrupted.load(Ordering::Acquire)
        {
            return None;
        }
        std::mem::take(&mut *table)
    };
    let mut joined = discovery.is_ok();
    for peer in peers {
        joined &= peer.thread.join().is_ok();
    }
    shared.joined.store(joined, Ordering::Release);
    Some(shared.kernel.release())
}

// Only WouldBlock proves the listener queue was empty. A seal probes the
// same queue under this lock before declaring that all clients have left.
fn accept_one(
    listener: &TcpListener,
    shared: &Arc<Shared>,
    peers: &mut Vec<Connection>,
) -> io::Result<bool> {
    let accepted = listener.accept();
    // If accept ran out of descriptors, retired controls can free some.
    peers.retain(|p| !p.thread.is_finished());
    let stream = match accepted {
        Ok((stream, _)) => stream,
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
        Err(error) => {
            // The failing call can remove a pending connection. A future
            // empty probe cannot establish what happened to that client.
            shared.worker_failed.store(true, Ordering::Release);
            return Err(error);
        }
    };

    // No accepted socket may silently disappear on the way to its worker.
    // Apply even the socket mode here, before the worker can be observed.
    let start = || {
        if peers.len() >= CONNECTIONS_HELD && !give_way(peers) {
            return Err(io::Error::other("NFS connection table full"));
        }
        stream.set_nonblocking(true)?;
        let control = stream.try_clone()?;
        peers.push(Connection::start(stream, control, shared)?);
        Ok(true)
    };
    start().inspect_err(|_| shared.worker_failed.store(true, Ordering::Release))
}

impl Server {
    /// Publish this export's TCP port for MOUNT and NFS v3 over loopback.
    /// The system client queries 111. Port zero selects a test endpoint.
    /// A collision leaves the data server running and does not claim either socket.
    pub fn publish_port(&mut self, port: u16) -> io::Result<SocketAddr> {
        if self.published() || !self.serving() {
            return Err(io::Error::other("expected one live unpublished export"));
        }
        let mapper = crate::discovery::Mapper::start(self.address, port)?;
        mapper.check()?;
        let address = mapper.address();
        *self
            .shared
            .admission
            .mapper
            .lock()
            .map_err(|_| io::Error::other("NFS discovery state unavailable"))? = Some(mapper);
        Ok(address)
    }

    /// The Workspace root handle was sent in a private MNT or a successful
    /// private child LOOKUP. A public directory MNT never qualifies.
    /// This alone proves neither a drive mapping nor a flush.
    pub fn mount_replied(&self) -> bool {
        self.shared.has_granted()
    }

    /// Completed private MNT or UNC child LOOKUP grants for this export.
    /// A controller can observe a new grant after client idle. Like UMNT,
    /// the count identifies neither a process nor an authorized detach.
    pub fn mount_replies(&self) -> u64 {
        self.shared.mount_replies.load(Ordering::Acquire)
    }

    /// A Workspace grant is being sent or has completed. The controller
    /// can acknowledge an export immediately after receiving its reply.
    /// This only admits a drain. Final release requires a successful send.
    pub fn mount_reply_pending_or_sent(&self) -> bool {
        self.shared.granting.load(Ordering::Acquire) != 0 || self.mount_replied()
    }

    /// Successfully answered UMNT calls for this exact private path or
    /// its public UNC parent after a grant. These can include Windows
    /// probes. Never use the count as permission to detach.
    pub fn unmount_replies(&self) -> u64 {
        self.shared.unmount_replies.load(Ordering::Acquire)
    }

    /// A snapshot of the accept and discovery threads. This cannot establish
    /// that a client mounted the export or that a drive is still mapped.
    pub fn serving(&self) -> bool {
        self.shared.healthy(&self.lifecycle())
    }

    fn published(&self) -> bool {
        self.shared
            .admission
            .mapper
            .lock()
            .map_or(true, |mapper| mapper.is_some())
    }

    /// Only for a controller that explicitly closed and verified its UNC
    /// writers. A redirector may keep idle sockets. Reject partial records
    /// and unknown replies, and prevent dispatch of any later bytes. This
    /// cannot establish whether the OS has dirty buffers of its own.
    pub fn seal_unc(&mut self) -> io::Result<()> {
        if !self.shared.kernel.is_windows_unc() || self.published() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a UNC export without discovery",
            ));
        }
        // No worker needs the table lock to finish a request or reply.
        // Admission, reserved reads and final replies share a single limit.
        let deadline = crate::windows_stream::Deadline::unc();
        let _admission = deadline.lock(&self.shared.admission.peers)?;
        self.shared
            .records
            .seal(Some(deadline), || self.serving() && self.mount_replied())?;
        self.shared.admission.sealed.store(true, Ordering::Release);
        Ok(())
    }

    /// Report listener and worker errors to a caller that needs a checked detach.
    pub fn stop_discovery(&mut self) -> io::Result<()> {
        self.shared.stop_discovery()
    }

    /// Whether this export refuses all changes.
    pub fn read_only(&self) -> bool {
        self.shared.config.read_only
    }

    /// After the synchronous direct or drive client has closed, wait for
    /// registered connections and accept any queued arrivals before sealing.
    /// The successful final empty probe is the admission boundary.
    pub fn seal_direct(&mut self, wait: Duration) -> io::Result<()> {
        if self.shared.kernel.is_windows_unc() || self.published() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected direct or drive export without discovery",
            ));
        }
        let life = self.lifecycle.get_mut().unwrap_or_else(|e| e.into_inner());
        let listener = life
            .spare
            .as_ref()
            .ok_or_else(|| io::Error::other("NFS listener closed"))?;
        let since = Instant::now();
        loop {
            match self.shared.admission.peers.try_lock() {
                Ok(mut peers) => {
                    if !self.shared.healthy(life) {
                        return Err(io::Error::other("NFS server did not stay healthy"));
                    }
                    if peers.iter().all(|peer| peer.thread.is_finished())
                        && !accept_one(listener, &self.shared, &mut peers)?
                    {
                        self.shared.records.seal(None, || {
                            self.shared.healthy(life)
                                && (!self.shared.config.windows_client || self.shared.has_granted())
                        })?;
                        self.shared.admission.sealed.store(true, Ordering::Release);
                        return Ok(());
                    }
                }
                Err(TryLockError::Poisoned(_)) => {
                    return Err(io::Error::other("NFS connection state unavailable"))
                }
                Err(TryLockError::WouldBlock) => {}
            }
            let remaining = wait.saturating_sub(since.elapsed());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "NFS client still connected",
                ));
            }
            thread::sleep(remaining.min(WAKE_PAUSE));
        }
    }

    /// Stop this export after an unconfirmed close. Unlike shutdown, this
    /// never joins a procedure or releases kernel holdings. Keep the opaque
    /// result with the failed mount. It cannot be used to resume the export.
    pub fn interrupt(mut self) -> impl fmt::Debug + Send + 'static {
        self.shared
            .admission
            .interrupted
            .store(true, Ordering::Release);
        drop(self.stop_discovery());
        self.shared.stopping.store(true, Ordering::Release);
        let life = self.lifecycle.get_mut().unwrap_or_else(|e| e.into_inner());
        let accept = life.accept.take();
        if let Some(worker) = &accept {
            worker.thread().unpark();
        }
        drop(life.spare.take());
        // Shared owns the connection table. No connection lock or join
        // is needed here, including during admission or peer eviction.
        Interrupted {
            _owner: self.shared.clone(),
            _accept: accept,
        }
    }
}

// Keep the actual kernel and worker handles, including a procedure that is
// still executing. Dropping custody must not turn into an implicit shutdown.
struct Interrupted {
    _owner: Arc<Shared>,
    _accept: Option<JoinHandle<Option<Released>>>,
}
impl fmt::Debug for Interrupted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Interrupted Windows NFS export")
    }
}
