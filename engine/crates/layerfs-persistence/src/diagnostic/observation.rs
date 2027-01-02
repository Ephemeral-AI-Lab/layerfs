//! Audit options and streamed observations.
use crate::backend::error::BackendError;
use std::time::{Duration, Instant};

/// Requested coverage and deadline of one audit.
#[derive(Clone, Copy, Debug, Default)]
pub struct Options<'a> {
    /// Omit exhaustive pack, canonical object and namespace/content reads.
    pub quick: bool,
    /// Absolute deadline; expiration leaves coverage incomplete.
    pub deadline: Option<Instant>,
    /// Caller cancellation; checked by SQL interruption and bounded readers.
    pub cancelled: Option<&'a std::sync::atomic::AtomicBool>,
}

impl Options<'_> {
    /// Run with a watcher only while this caller owns the connection.
    /// Joining before returning keeps interrupts out of cleanup and reuse.
    pub(crate) fn watch_sqlite<T>(
        self,
        name: &str,
        interrupt: rusqlite::InterruptHandle,
        join_error: BackendError,
        run: impl FnOnce() -> T,
    ) -> Result<T, BackendError> {
        if self.deadline.is_none() && self.cancelled.is_none() {
            return Ok(run());
        }
        std::thread::scope(|scope| {
            let (done, ended) = std::sync::mpsc::channel::<()>();
            let watcher = std::thread::Builder::new()
                .name(name.into())
                .spawn_scoped(scope, move || loop {
                    const POLL: Duration = Duration::from_millis(20);
                    let wait = if self.check().is_err() {
                        // SQLite clears an idle interrupt at the next statement.
                        // Keep the stop effective without spinning on an expired deadline.
                        interrupt.interrupt();
                        POLL
                    } else {
                        self.deadline.map_or(POLL, |end| {
                            end.saturating_duration_since(Instant::now()).min(POLL)
                        })
                    };
                    if !matches!(
                        ended.recv_timeout(wait),
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                    ) {
                        break;
                    }
                })
                .map_err(|_| BackendError::Capacity)?;
            let result = run();
            drop(done);
            watcher.join().map_err(|_| join_error)?;
            Ok(result)
        })
    }

    pub(crate) fn check(&self) -> Result<(), crate::backend::error::BackendError> {
        if self.deadline.is_some_and(|d| Instant::now() >= d)
            || self
                .cancelled
                .is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed))
        {
            Err(crate::backend::error::BackendError::Cancelled)
        } else {
            Ok(())
        }
    }
}

/// Outcome of one observed stage. Unsupported coverage is never a pass.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    /// Completed checks found no inconsistency.
    Pass,
    /// A concrete inconsistency was observed.
    Fail,
    /// Coverage was intentionally excluded.
    Skipped,
    /// Coverage could not be established.
    Unknown,
}

/// Streaming diagnostic observation; finding retention belongs to the caller.
#[derive(Clone, Debug)]
pub struct Observation {
    /// Stable check identifier within Store integrity.
    pub id: &'static str,
    /// Exact stage outcome.
    pub outcome: Outcome,
    /// Checked entity identity, counts, or coverage explanation; never credentials.
    pub message: String,
    /// Object involved in a content finding, when the check can identify it.
    pub object: Option<layerfs_content::ObjectId>,
    /// Original head label for a project finding, when one is known.
    pub label: Option<String>,
    /// Verify stage, counters or reach update carried by this observation.
    pub update: Option<Update>,
}

/// A phase of a full data audit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    /// Backend-provided consistency checks.
    Physical,
    /// LayerFS schema, identity, history and lineage checks.
    Structural,
    /// Pack, canonical object and namespace checks.
    Content,
}

/// Live heads reaching an audited object.
#[derive(Clone, Debug)]
pub struct Reach {
    /// The first eight project and Branch names in lexical order.
    pub heads: Vec<(String, String)>,
    /// The number of live heads that reach this object.
    pub count: u64,
}

/// Progress and reach facts from the same view as the observations.
#[derive(Clone, Debug)]
pub enum Update {
    /// Begin a phase, ahead of its first potentially blocking read.
    Start(Phase),
    /// The phase reached the end of its checks.
    End(Phase),
    /// Absolute audited object and namespace counts so far.
    Scanned {
        /// Canonical objects attempted.
        objects: u64,
        /// Distinct namespace checks attempted.
        trees: u64,
    },
    /// Absolute object count from the Store inventory.
    Objects(u64),
    /// Content verification totals and cumulative progress (objects, packs, pack bytes).
    ContentProgress {
        /// Canonical objects attempted so far.
        objects: u64,
        /// Total canonical objects in the Store inventory.
        objects_total: u64,
        /// Physical packs audited so far.
        packs: u64,
        /// Total physical packs in the Store inventory.
        packs_total: u64,
        /// Physical pack bytes audited so far.
        bytes: u64,
        /// Total physical pack bytes in the Store inventory.
        bytes_total: u64,
    },
    /// Absolute namespace count from historical root qualification.
    Trees(u64),
    /// Absolute live head count from the Store inventory.
    Heads(u64),
    /// Exact live head attribution for the identified object.
    Reach(Reach),
}

impl Observation {
    /// Constructs an observation that names a check and its outcome.
    pub fn new(id: &'static str, outcome: Outcome, message: impl Into<String>) -> Self {
        Self {
            id,
            outcome,
            message: message.into(),
            object: None,
            label: None,
            update: None,
        }
    }

    pub(crate) fn for_object(mut self, id: &[u8], label: Option<&str>) -> Self {
        self.object = layerfs_content::ObjectId::from_bytes(id).ok();
        self.label = label.map(str::to_owned);
        self
    }

    pub(crate) fn update(
        observer: &mut dyn FnMut(Self),
        update: Update,
        object: Option<layerfs_content::ObjectId>,
    ) {
        observer(Self {
            update: Some(update),
            object,
            ..Self::new("store.audit.update", Outcome::Pass, "")
        });
    }
}

pub(crate) fn emit(
    observer: &mut dyn FnMut(Observation),
    id: &'static str,
    outcome: Outcome,
    message: impl Into<String>,
) {
    observer(Observation::new(id, outcome, message));
}

/// Bounded host resolution supplied by the network-owning control layer.
/// Implementations must finish by the deadline and reap any helper process.
pub type Resolver<'a> =
    dyn FnMut(&str, u16, Instant) -> std::io::Result<Vec<std::net::SocketAddr>> + 'a;

/// Preserve typed availability failures instead of asserting corrupted bytes.
pub(crate) fn storage_outcome(error: &layerfs_storage::StorageError) -> Outcome {
    use layerfs_storage::{port::PersistenceError as P, StorageError as S};
    match error {
        S::Io(error)
            if matches!(
                error.get_ref().and_then(|e| e.downcast_ref::<P>()),
                Some(P::Malformed)
            ) =>
        {
            Outcome::Fail
        }
        S::Content(layerfs_content::ContentError::ProviderFailure { .. })
        | S::Io(_)
        | S::Busy
        | S::OwnershipUnavailable
        | S::UnsupportedPolicy { .. }
        | S::UnknownOutcome { .. }
        | S::CapacityExceeded { .. } => Outcome::Unknown,
        _ => Outcome::Fail,
    }
}
