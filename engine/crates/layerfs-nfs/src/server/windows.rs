//! Windows TCP admission and retirement. Each probe is nonblocking.
//! Only the connection table protects accept, initialization and publication.
//! Filesystem workers never take this lock.
use super::{give_way, Connection, Server, Shared, CONNECTIONS_HELD, PAUSE, WAKE_PAUSE};
use std::{
    fmt, io,
    net::{Shutdown, TcpListener},
    sync::{atomic::Ordering, Arc, TryLockError},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

impl Shared {
    pub(super) fn has_granted(&self) -> bool {
        self.mount_replies.load(Ordering::Acquire) != 0
    }
}

pub(super) fn accept_loop(listener: &TcpListener, shared: &Arc<Shared>) {
    while !shared.stopping.load(Ordering::Acquire) {
        let result = {
            let Ok(mut peers) = shared.connections.lock() else {
                shared.worker_failed.store(true, Ordering::Release);
                break;
            };
            if shared.stopping.load(Ordering::Acquire) {
                break;
            }
            accept_one(listener, shared, &mut peers)
        };
        match result {
            Ok(true) => {}
            Ok(false) => thread::park_timeout(Duration::from_millis(4)),
            Err(_) => thread::park_timeout(PAUSE),
        }
    }
    // The acceptor is the last possible publisher of a worker. Wake
    // all admitted peers here, even if the controller has already returned
    // interrupted custody and a socket was being registered at that point.
    let peers = shared.connections.lock().unwrap_or_else(|e| e.into_inner());
    for peer in peers.iter() {
        drop(peer.control.shutdown(Shutdown::Both));
        peer.thread.thread().unpark();
    }
    shared.exited.store(true, Ordering::Release);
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
    /// After the synchronous direct or drive client has closed, wait for
    /// registered connections and accept any queued arrivals before sealing.
    /// The successful final empty probe is the admission boundary.
    pub fn seal_direct(&mut self, wait: Duration) -> io::Result<()> {
        if self.shared.kernel.is_windows_unc() || self.mapper.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected direct or drive export without discovery",
            ));
        }
        let listener = self
            .spare
            .as_ref()
            .ok_or_else(|| io::Error::other("NFS listener closed"))?;
        let since = Instant::now();
        loop {
            match self.shared.connections.try_lock() {
                Ok(mut peers) => {
                    if !self.serving() {
                        return Err(io::Error::other("NFS server did not stay healthy"));
                    }
                    if peers.iter().all(|peer| peer.thread.is_finished())
                        && !accept_one(listener, &self.shared, &mut peers)?
                    {
                        self.shared.records.seal(None, || {
                            self.serving()
                                && (!self.shared.config.windows_client || self.mount_replied())
                        })?;
                        self.shared.stopping.store(true, Ordering::Release);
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
        self.shared.stopping.store(true, Ordering::Release);
        let accept = self.accept.take();
        if let Some(worker) = &accept {
            worker.thread().unpark();
        }
        drop(self.spare.take());
        drop(self.stop_discovery());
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
    _accept: Option<JoinHandle<()>>,
}
impl fmt::Debug for Interrupted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Interrupted Windows NFS export")
    }
}
