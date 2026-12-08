//! One Workspace lock: connection, open state, lifecycle and counted work.
use super::{jobs::OwnerError, reclaim::drainer::Reclaimer, roster::backing::Backing};
use crate::{JobWork, OwnerWork, ServiceClass};
use layerfs_overlay::{Overlay, OverlayError};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Instant;

/// Whether a mount of this Workspace retained or panicked a kernel request,
/// whose owed reply attempt a Capture must not wait for indefinitely.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RetainedKernelRequest {
    #[default]
    None,
    /// The live mount reported a retained or panicked request: every Capture
    /// is refused until that mount is revoked.
    Live,
    /// That mount was revoked while at least one reply ticket was still
    /// pending. Capture stays refused while any ticket is pending (it may be
    /// an orphaned ticket of the revoked mount), and clears once none is.
    RevokedPending,
}

pub struct State {
    pub db: Option<Box<Overlay>>,
    pub work: OwnerWork,
    pub stopping: bool,
    pub failure: Option<Arc<OwnerError>>,
    pub maintenance_error: Option<Arc<OverlayError>>,
    pub cursor: layerfs_overlay::MaintenanceCursor,
    /// Bytes of mutation made while maintenance was due that no step has
    /// matched since (`reclaim::step::charge`).
    pub owed: u64,
    pub initial: Option<Arc<layerfs_overlay::CreationWork>>,
    pub backing: Option<Arc<Backing>>,
    /// Captures waiting for earlier reply attempts, and known installs
    /// waiting for earlier base sources: their frontiers stay finite.
    pub captures_waiting: u32,
    pub installs_waiting: u32,
    /// Merged Commits between their check of the active rows and their
    /// install (`hold.rs` `MutationHold`): mutations wait behind them.
    pub mutation_holds: u32,
    pub kernel_request_retained: RetainedKernelRequest,
}
pub struct Shared {
    pub namespace: i64,
    pub route: OnceLock<layerfs_vfs::Route>,
    pub state: Mutex<State>,
    pub changed: Condvar,
    /// Live maintenance holds (`hold.rs`): while any is taken, no step of
    /// queued maintenance runs. Outside the lock, so a hold lands while the
    /// reclaim thread keeps retaking it and stops it at its next step.
    pub held: AtomicU32,
    /// Foreground jobs and reply attempts waiting for the lock: the reclaim
    /// thread takes no step while any waits (`reclaim::step::turn`).
    pub waiting: AtomicU32,
    /// The reclaim thread stood aside for a waiting caller: the next caller
    /// to give the lock up hands the Workspace back (`hand_back`).
    pub parked: AtomicBool,
    /// The Workspace is in the reclaim thread's queue.
    pub queued: AtomicBool,
    /// The connection is closing: never queued again.
    pub retired: AtomicBool,
    /// A deferred job readied maintenance (a Commit's release, a terminal
    /// close): no step runs until a later job, reply attempt, `reclaim` or
    /// an ending hold hands the queue over.
    pub deferred: AtomicBool,
    pub reclaimer: Arc<Reclaimer>,
}
impl Shared {
    pub fn new(namespace: i64, reclaimer: Arc<Reclaimer>) -> Self {
        Self {
            namespace,
            parked: AtomicBool::new(false),
            queued: AtomicBool::new(false),
            retired: AtomicBool::new(false),
            deferred: AtomicBool::new(false),
            reclaimer,
            route: OnceLock::new(),
            state: Mutex::new(State {
                db: None,
                work: OwnerWork::default(),
                stopping: false,
                failure: None,
                maintenance_error: None,
                cursor: layerfs_overlay::MaintenanceCursor::default(),
                owed: 0,
                initial: None,
                backing: None,
                captures_waiting: 0,
                installs_waiting: 0,
                mutation_holds: 0,
                kernel_request_retained: RetainedKernelRequest::None,
            }),
            changed: Condvar::new(),
            held: AtomicU32::new(0),
            waiting: AtomicU32::new(0),
        }
    }
}
impl State {
    /// A later mutation waits behind a waiting Capture or a held merged
    /// install, and a later source acquisition behind a waiting known install.
    pub fn behind_frontier(&self, class: ServiceClass) -> bool {
        match class {
            ServiceClass::Mutation => self.captures_waiting != 0 || self.mutation_holds != 0,
            ServiceClass::Source => self.installs_waiting != 0,
            _ => false,
        }
    }
    /// Enters or leaves the waiting frontier of one Capture or install. True
    /// when one left: jobs that waited behind it may now run.
    pub fn front(
        &mut self,
        ready: Option<super::jobs::Readiness>,
        fronted: &mut bool,
        wanted: bool,
    ) -> bool {
        let count = match ready {
            Some(super::jobs::Readiness::Capture) => &mut self.captures_waiting,
            Some(super::jobs::Readiness::Install(_)) => &mut self.installs_waiting,
            None => return false,
        };
        match (*fronted, wanted) {
            (false, true) => *count += 1,
            (true, false) => *count -= 1,
            _ => return false,
        }
        *fronted = wanted;
        !wanted
    }
    /// One hold of this connection. A foreground job is counted in its class;
    /// a maintenance step only in the maintenance totals, never in both.
    pub fn record(&mut self, class: ServiceClass, work: &JobWork, maintenance: bool) {
        if maintenance {
            self.work.sql_maintenance.accumulate(work.sql);
            self.work.allocation_maintenance.accumulate(work.allocation);
            self.work.payload_maintenance.accumulate(work.payload);
            self.work.maintenance_jobs = self.work.maintenance_jobs.saturating_add(1);
            self.work.maintenance_ns = self.work.maintenance_ns.saturating_add(work.hold_ns);
        } else {
            self.work.jobs[class as usize] = self.work.jobs[class as usize].saturating_add(1);
            self.work.lock_wait_ns[class as usize] =
                self.work.lock_wait_ns[class as usize].saturating_add(work.lock_wait_ns);
            self.work.hold_ns[class as usize] =
                self.work.hold_ns[class as usize].saturating_add(work.hold_ns);
            self.work.sql_foreground.accumulate(work.sql);
            self.work.allocation_foreground.accumulate(work.allocation);
            self.work.payload_foreground.accumulate(work.payload);
        }
    }
}
/// Hands the Workspace back when a foreground caller leaves, by any path: the
/// reclaim thread may have stood aside for it. Declare it before the lock
/// guard, so it drops after the lock is released.
pub struct HandBack<'a>(pub &'a Arc<Shared>);
impl Drop for HandBack<'_> {
    fn drop(&mut self) {
        self.0.hand_back(false);
    }
}
impl Shared {
    /// Takes the lock as a foreground caller, counted in `waiting` while it
    /// waits, so the reclaim thread takes no step ahead of it. The caller
    /// holds a `HandBack`.
    pub fn foreground<T>(&self, lock: impl FnOnce() -> T) -> T {
        self.waiting.fetch_add(1, Ordering::AcqRel);
        let locked = lock();
        self.waiting.fetch_sub(1, Ordering::AcqRel);
        locked
    }
    /// Queues this Workspace for the reclaim thread when the caller saw work
    /// (`wanted`) or the thread had stood aside. A foreground caller calls it
    /// as it gives the lock up, or before it waits for one of the others.
    pub fn hand_back(self: &Arc<Self>, wanted: bool) {
        if self.parked.swap(false, Ordering::AcqRel) | wanted {
            self.reclaimer.signal(self);
        }
    }
    /// Gives the reclaim thread the queue, what a deferred job left included.
    pub fn hand_over(self: &Arc<Self>) {
        self.deferred.store(false, Ordering::Release);
        self.hand_back(true);
    }
}
pub fn elapsed(start: Instant) -> u64 {
    start.elapsed().as_nanos().min(u64::MAX as u128) as u64
}
