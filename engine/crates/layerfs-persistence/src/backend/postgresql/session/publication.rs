//! Publication peers: connections a Save owns to publish captured waves
//! while it prepares the next (#342).
use super::connection::Session;
use crate::backend::error::BackendError;
use crate::SqlWork;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex, Weak,
};

/// Publication peers one writer session keeps open at once, for every Save
/// on it together (#342): four reached the measured upload ceiling of the
/// Store path (129 MB/s; eight, 131 MB/s). A Save that finds none free
/// publishes on the writer, as a Save without peers does; it never waits.
pub(crate) const PUBLICATION_PEERS: usize = 4;

/// One publication peer, owned by the Save that opened it (#342). Dropping
/// it closes the peer and, under the writer's closed-peer work lock, adds
/// the peer's work there and takes it off the writer's peer list, so
/// `diagnostics` counts it exactly once; then it frees its place under
/// [`PUBLICATION_PEERS`].
pub(crate) struct PublicationLease {
    session: Arc<Session>,
    closed_work: Arc<Mutex<SqlWork>>,
    peers: Arc<Mutex<Vec<Weak<Session>>>>,
    _place: PeerPlace,
}

impl PublicationLease {
    pub(crate) fn session(&self) -> &Arc<Session> {
        &self.session
    }
}

impl Drop for PublicationLease {
    fn drop(&mut self) {
        let mut closed = self
            .closed_work
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.session.close();
        // A peer's diagnostics read its own counters only; they fail only
        // on a poisoned lock, and then its work is not counted.
        if let Ok(work) = self.session.diagnostics() {
            closed.accumulate(&work);
        }
        if let Ok(mut peers) = self.peers.lock() {
            peers.retain(|peer| !std::ptr::eq(peer.as_ptr(), Arc::as_ptr(&self.session)));
        }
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
    /// The publication peers Saves hold now.
    pub(super) fn publication_sessions_open(&self) -> Vec<Arc<Session>> {
        self.publication_peers
            .lock()
            .map(|guard| guard.iter().filter_map(std::sync::Weak::upgrade).collect())
            .unwrap_or_default()
    }

    /// A writable session of its own for one Save, which publishes captured
    /// waves on it while it prepares the next on this one (#342). It shares
    /// this session's generation fence, as the mount peer does, and takes
    /// the lane for each publication itself. The Save owns it through the
    /// lease, so no other Save uses or closes it; dropping the lease closes
    /// it. At most [`PUBLICATION_PEERS`] are open on this session at once,
    /// for every Save together: past that, `None` at once, never a wait.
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
        let lease = PublicationLease {
            session: self.open_peer(false)?,
            closed_work: Arc::clone(&self.publication_closed),
            peers: Arc::clone(&self.publication_peers),
            _place: place,
        };
        let mut peers = self
            .publication_peers
            .lock()
            .map_err(|_| BackendError::Unknown)?;
        // Checked under the lock `close` takes after setting it, so a peer
        // is never registered after `close` looked for them.
        if self.closed.load(Ordering::SeqCst) {
            return Err(BackendError::Closed);
        }
        // `enable_reopen` may have run while the connection was opening.
        if self.reopens.load(Ordering::SeqCst) {
            lease.session.reopens.store(true, Ordering::SeqCst);
        }
        peers.retain(|peer| peer.strong_count() > 0);
        peers.push(Arc::downgrade(&lease.session));
        drop(peers);
        Ok(Some(lease))
    }
}
