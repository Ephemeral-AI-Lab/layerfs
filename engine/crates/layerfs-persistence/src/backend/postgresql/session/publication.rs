//! Publication peers: connections a Save or parallel Commit owns to run
//! concurrently with the main writer (#342, #389).
use super::connection::Session;
use crate::backend::error::BackendError;
use crate::SqlWork;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex, Weak,
};
use std::time::{Duration, Instant};

/// Publication peers one writer session keeps open at once, shared across
/// Saves and parallel Commits (#342, #389): four reached the measured ceiling
/// of both paths. Past that, `publication_lease` returns `None` at once, never
/// waiting.
pub(crate) const PUBLICATION_PEERS: usize = 4;

/// Idle peers close on their own after this duration down to zero (#389).
const PEER_IDLE_TIMEOUT: Duration = Duration::from_secs(10);
/// Reaper poll interval; uses plain sleep (no shared condvar with callers).
const PEER_REAP_INTERVAL: Duration = Duration::from_secs(3);

/// One publication peer, leased by a Save or parallel Commit (#342, #389).
/// Dropping a healthy lease returns the peer to the parent session's bounded
/// idle cache (up to [`PUBLICATION_PEERS`], reaped after [`PEER_IDLE_TIMEOUT`]);
/// an unhealthy or closed peer is retired immediately and its work accumulated
/// into `closed_work` so `diagnostics` counts every peer exactly once.
pub(crate) struct PublicationLease {
    session: Arc<Session>,
    closed_work: Arc<Mutex<SqlWork>>,
    peers: Arc<Mutex<Vec<Weak<Session>>>>,
    idle: Arc<Mutex<Vec<(Arc<Session>, Instant)>>>,
    parent_closed: Arc<AtomicBool>,
    _place: PeerPlace,
}

impl PublicationLease {
    pub(crate) fn session(&self) -> &Arc<Session> {
        &self.session
    }
}

fn retire_peer(
    session: &Arc<Session>,
    closed_work: &Mutex<SqlWork>,
    peers: &Mutex<Vec<Weak<Session>>>,
) {
    let mut closed = closed_work
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    session.close();
    if let Ok(work) = session.diagnostics() {
        closed.accumulate(&work);
    }
    if let Ok(mut list) = peers.lock() {
        list.retain(|peer| !std::ptr::eq(peer.as_ptr(), Arc::as_ptr(session)));
    }
}

impl Drop for PublicationLease {
    fn drop(&mut self) {
        if !self.parent_closed.load(Ordering::SeqCst) && !self.session.is_quarantined_or_closed() {
            if let Ok(mut idle) = self.idle.lock() {
                if !self.parent_closed.load(Ordering::SeqCst) && idle.len() < PUBLICATION_PEERS {
                    idle.push((Arc::clone(&self.session), Instant::now()));
                    return;
                }
            }
        }
        retire_peer(&self.session, &self.closed_work, &self.peers);
    }
}

/// A place held under [`PUBLICATION_PEERS`], freed when dropped.
struct PeerPlace(Arc<AtomicUsize>);

impl Drop for PeerPlace {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Session {
    /// The publication peers currently open (leased or idle).
    pub(super) fn publication_sessions_open(&self) -> Vec<Arc<Session>> {
        self.publication_peers
            .lock()
            .map(|guard| guard.iter().filter_map(std::sync::Weak::upgrade).collect())
            .unwrap_or_default()
    }

    /// Drains and retires all idle peers on `Session::close`.
    pub(super) fn drain_idle_peers(&self) {
        let drained: Vec<(Arc<Session>, Instant)> = self
            .publication_idle
            .lock()
            .map(|mut guard| std::mem::take(&mut *guard))
            .unwrap_or_default();
        for (peer, _) in drained {
            retire_peer(&peer, &self.publication_closed, &self.publication_peers);
        }
    }

    fn ensure_idle_reaper(&self) {
        if self.publication_reaper.swap(true, Ordering::SeqCst) {
            return;
        }
        // Weak refs only: if Session is dropped without close(), the reaper
        // sees upgrade() == None on its next wake and exits without leaking.
        let idle_w = Arc::downgrade(&self.publication_idle);
        let closed_work_w = Arc::downgrade(&self.publication_closed);
        let peers_w = Arc::downgrade(&self.publication_peers);
        let parent_closed_w = Arc::downgrade(&self.closed);
        let _ = std::thread::Builder::new()
            .name("layerfs-pg-peer-reaper".into())
            .spawn(move || loop {
                std::thread::sleep(PEER_REAP_INTERVAL);
                let (Some(idle), Some(closed_work), Some(peers), Some(parent_closed)) = (
                    idle_w.upgrade(),
                    closed_work_w.upgrade(),
                    peers_w.upgrade(),
                    parent_closed_w.upgrade(),
                ) else {
                    break;
                };
                if parent_closed.load(Ordering::SeqCst) {
                    break;
                }
                let now = Instant::now();
                let mut expired = Vec::new();
                if let Ok(mut guard) = idle.lock() {
                    let mut i = 0;
                    while i < guard.len() {
                        if now.duration_since(guard[i].1) >= PEER_IDLE_TIMEOUT
                            || guard[i].0.is_quarantined_or_closed()
                        {
                            expired.push(guard.swap_remove(i).0);
                        } else {
                            i += 1;
                        }
                    }
                }
                for peer in expired {
                    retire_peer(&peer, &closed_work, &peers);
                }
            });
    }

    /// A writable peer session under the shared [`PUBLICATION_PEERS`] budget
    /// (#342, #389). Reuses a healthy idle peer when one is available, else
    /// opens a fresh peer via `open_peer(false)` (which runs `#813` pooler
    /// detection). Returns `Ok(None)` at once when all slots are in use.
    pub(crate) fn publication_lease(&self) -> Result<Option<PublicationLease>, BackendError> {
        if !self.writable {
            return Err(BackendError::ReadOnly);
        }
        if self.closed.load(Ordering::SeqCst) {
            return Err(BackendError::Closed);
        }
        let claimed =
            self.publication_open
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |open| {
                    (open < PUBLICATION_PEERS).then_some(open + 1)
                });
        if claimed.is_err() {
            return Ok(None);
        }
        // From here the place is held: it is freed however this ends.
        let place = PeerPlace(Arc::clone(&self.publication_open));
        let mut reused = None;
        loop {
            let popped = self
                .publication_idle
                .lock()
                .ok()
                .and_then(|mut guard| guard.pop());
            let Some((peer, _)) = popped else {
                break;
            };
            if !peer.is_quarantined_or_closed() {
                reused = Some(peer);
                break;
            }
            retire_peer(&peer, &self.publication_closed, &self.publication_peers);
        }

        let session = match reused {
            Some(peer) => peer,
            None => {
                let peer = self.open_peer(false)?;
                let mut peers = self
                    .publication_peers
                    .lock()
                    .map_err(|_| BackendError::Unknown)?;
                if self.closed.load(Ordering::SeqCst) {
                    return Err(BackendError::Closed);
                }
                if self.reopens.load(Ordering::SeqCst) {
                    peer.reopens.store(true, Ordering::SeqCst);
                }
                peers.retain(|p| p.strong_count() > 0);
                peers.push(Arc::downgrade(&peer));
                drop(peers);
                peer
            }
        };
        self.ensure_idle_reaper();
        Ok(Some(PublicationLease {
            session,
            closed_work: Arc::clone(&self.publication_closed),
            peers: Arc::clone(&self.publication_peers),
            idle: Arc::clone(&self.publication_idle),
            parent_closed: Arc::clone(&self.closed),
            _place: place,
        }))
    }
}
