//! Original Commit knowledge, publication outcome and local ownership receipts.
use crate::store::PortError;
use crate::OwnerError;
use layerfs_content::{
    filesystem::{FilesystemRootId, FilesystemUpdateCounters},
    merge::{Conflict, LwwDecision},
    ContentError, ObjectId,
};
use layerfs_history::{
    BranchSnapshot, CommitId, CommitOutcome, CommitRequest, HistoryError, WorkspaceId,
};
use layerfs_overlay::{Capture, CapturedReader, OperationOwner};
use layerfs_storage::{Diagnostics, StorageError, WriteOutcome};
use layerfs_vfs::Route;
use layerfs_vfs::{CapturedNamespaceCustody, CapturedNamespaceWork, PreparedBase, WorkspaceError};
use std::{fmt, sync::Arc};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommitPhase {
    Admission,
    Capture,
    Begin,
    Construct,
    Finish,
    Validate,
    Publish,
    Install,
}

impl CommitPhase {
    /// Its stable name in answers (§8.5 evidence): not its `Debug` text.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admission => "admission",
            Self::Capture => "capture",
            Self::Begin => "begin",
            Self::Construct => "construct",
            Self::Finish => "finish",
            Self::Validate => "validate",
            Self::Publish => "publish",
            Self::Install => "install",
        }
    }
}

#[derive(Debug)]
pub enum CommitError {
    InFlight,
    Context(&'static str),
    Storage(StorageError),
    Construction {
        original: Box<CommitError>,
        storage: StorageError,
    },
    Content {
        error: ContentError,
        provider: Option<Arc<PortError>>,
    },
    History(HistoryError),
    Workspace(WorkspaceError),
    Owner(OwnerError),
    /// Previously conflicted files still hold marker blocks; nothing is
    /// published.
    Markers(Vec<String>),
    /// Refused before publication or installation. Path discovery is
    /// bounded and never runs in the publication lane.
    LocalFileLoss {
        serial: u64,
        path: Option<String>,
    },
    /// The head moved again after the merge, by more paths than the
    /// in-lane merge takes; nothing is published (#355).
    LaneMerge {
        paths: u64,
        limit: u64,
    },
    /// The head moved again after the merge and changed a file this Commit
    /// changed too, larger than the in-lane merge reads (`limit` bytes) but
    /// within what the merge before the lane merges line by line; nothing
    /// is published, and the next Commit decides it before the lane: it
    /// merges the file, or reports its conflict (#1265).
    LaneText {
        bytes: u64,
        limit: u64,
    },
    /// A merge would install a root other than the Workspace's own while
    /// rows written after the capture change what the merge changed: those
    /// rows were computed against the old base (`live.rs`). Nothing is
    /// published; the capture folds back, and a later Commit takes those
    /// rows too. `paths` names some of them, at most `LIVE_CONFLICT_PATHS`.
    LiveConflict {
        paths: Vec<String>,
    },
}
/// What the product constructor's one namespace attempt acquired, counted and
/// released. A named reader or owner here was acquired and is not known
/// released: it is the caller's exact custody, never released on Drop.
#[derive(Debug, Default)]
pub struct CapturedConstruction {
    /// The producer's counted adapter work, once it has run.
    pub work: Option<CapturedNamespaceWork>,
    /// Content's filesystem work of a successful update.
    pub counters: Option<FilesystemUpdateCounters>,
    pub reader: Option<CapturedReader>,
    pub operation: Option<OperationOwner>,
    /// A failed attempt's record and file custody while its owners are kept.
    pub custody: Option<Box<CapturedNamespaceCustody>>,
    /// Releases known done, in attempt order: reader, then owner. Each
    /// receipt is dropped once read.
    pub released: Vec<ReleasedOwner>,
    /// The submission failure that ended the release sequence.
    pub release_error: Option<OwnerError>,
    /// Both threads' hand-over walls of the pipeline, once it ran.
    pub handoff: CommitHandoff,
}
/// Hand-off call walls between the construct producer thread and the Save
/// thread during one pipelined Commit. The two threads' walls overlap each
/// other and the Commit's phases; never add them to either.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CommitHandoff {
    /// Save thread wall accepting finalized objects and serving the
    /// producer's reads.
    pub accept_ns: u64,
    /// Save thread wall waiting for the producer's next message or its
    /// result, immediate receives included.
    pub wait_ns: u64,
    /// Producer wall handing a message to the queue, non-blocking sends
    /// included.
    pub blocked_ns: u64,
    /// Producer wall waiting for the Save thread to answer a same-Save read.
    pub read_wait_ns: u64,
}
/// One owner of a namespace attempt whose release is known done.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReleasedOwner {
    Reader,
    Operation,
}
impl CapturedConstruction {
    /// True while an acquired reader or operation owner is not known released.
    pub const fn retained(&self) -> bool {
        self.reader.is_some() || self.operation.is_some()
    }
}
/// What one Workspace Commit asks for besides the Workspace itself.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CommitOptions {
    /// Publish over a moved head instead of merging.
    pub force: bool,
    /// Description of the captured filesystem change.
    pub message: Option<String>,
    /// Who makes the Commit (#1104).
    pub caller: Option<String>,
    /// The head the Commit must be made over (`--expected`): the node the
    /// Branch answers as its head, its head Commit or else its base Layer.
    /// Checked when the head is read and again inside the publication's
    /// own transaction; another head is refused `HeadMoved` and nothing is
    /// published. A forced Commit then displaces only this head.
    pub expected: Option<layerfs_history::NodeId>,
    /// The Workspace is mounted with the kernel writeback cache. A merge
    /// that changes a regular file the kernel references is then refused
    /// `LiveConflict`: the kernel may cache that file's pages and size
    /// (`live.rs`).
    pub writeback: bool,
}
/// A Commit merged with a Branch head that moved since the Workspace bound.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MergeReport {
    /// Head the Workspace was bound to.
    pub from: Option<CommitId>,
    /// Head it merged with.
    pub head: Option<CommitId>,
    /// Conflicting paths; empty for a clean merge.
    pub conflicts: Vec<Conflict>,
    /// `.lww` decisions.
    pub lww: Vec<LwwDecision>,
    /// Marker verdicts of the conflicted files the merge wrote, by content
    /// root ([`layerfs_content::merge::MergeOutcome::verdicts`]): they seed
    /// the pending merge's (#272).
    pub verdicts: Vec<(ObjectId, bool)>,
    /// Paths a conflicted merge changed in the Workspace view, at most
    /// 4,096 in path order.
    pub written: Vec<String>,
    /// True when `written` may omit changed paths: the comparison stopped at
    /// its bound (#355 F-041). False only for a complete list.
    pub written_truncated: bool,
    /// The files a conflicted merge wrote marker blocks into; the next
    /// Commit is refused while one of them still holds a block.
    pub marked: layerfs_content::merge::MarkedFiles,
    /// Paths the in-lane step decided when the head moved again after the
    /// merge; `None` when it did not (#355).
    pub lane_paths: Option<usize>,
    /// The merged root before its changed files got the merge's time
    /// (#1409). It has the installed root's sizes and names, so both are
    /// counted on it, without reading back the inodes that time rewrote.
    pub untimed: FilesystemRootId,
}
/// Known history publication followed by a known paired local base install,
/// or a conflicted merge installed locally with nothing published.
#[derive(Debug)]
pub struct CommitSuccess {
    /// The publication; `None` when the merge conflicted.
    pub history: Option<CommitOutcome>,
    /// The merge with a moved head, when one ran.
    pub merge: Option<MergeReport>,
    pub saved: WriteOutcome,
    pub storage: Diagnostics,
    /// The Save's stage walls and selection profile, as its handle
    /// recorded them (`Storage::save_work`); diagnostics, not a contract.
    pub save: Option<layerfs_storage::save::SaveWork>,
    /// `None` when an unchanged Workspace answered UpToDate without one.
    pub capture: Option<Capture>,
    /// The product constructor's receipt; None under a caller's constructor.
    pub namespace: Option<CapturedConstruction>,
    /// The Workspace's own captured root and the different root installed
    /// in its place (a merge, clean or with markers); the kernel may cache
    /// what changed between them.
    pub replaced: Option<(ObjectId, ObjectId)>,
}
/// No part of an original failed attempt is inferred from a subsequent read.
#[derive(Debug)]
pub struct CommitFailure {
    pub workspace: WorkspaceId,
    pub route: Route,
    pub binding: Option<BranchSnapshot>,
    pub phase: CommitPhase,
    pub error: CommitError,
    pub intent: Option<CommitRequest>,
    pub capture: Option<Capture>,
    pub prepared: Option<PreparedBase>,
    pub saved: Option<WriteOutcome>,
    pub storage: Option<Diagnostics>,
    /// Some means publication is known even if local install failed.
    pub published: Option<CommitOutcome>,
    pub local_error: Option<OwnerError>,
    /// False means capture/unknown custody remains; another Commit is refused.
    pub locally_settled: bool,
    /// The product constructor's receipt, when its closure ran.
    pub namespace: Option<CapturedConstruction>,
    /// For a merge: the Workspace's own constructed root and the serials
    /// the merge changed against it (`live.rs`), which an install of the
    /// merged root checks again.
    pub merged_over: Option<(FilesystemRootId, Arc<[u64]>)>,
    /// The Commit ran for a writeback Workspace: that install checks the
    /// kernel's references too (`live.rs`).
    pub writeback: bool,
}
impl CommitFailure {
    pub(super) fn new(error: CommitError, workspace: WorkspaceId, route: Route) -> Self {
        Self {
            workspace,
            route,
            binding: None,
            phase: CommitPhase::Admission,
            error,
            intent: None,
            capture: None,
            prepared: None,
            saved: None,
            storage: None,
            published: None,
            local_error: None,
            locally_settled: false,
            namespace: None,
            merged_over: None,
            writeback: false,
        }
    }
}
impl CommitFailure {
    /// Whether this failure leaves its outcome unknown. Before the Publish
    /// phase nothing in history can have changed (`commit_branch` is the
    /// only write that publishes), so only local uncertainty counts there,
    /// as it does after a known publication; an unanswered publication is
    /// uncertain on any unknown outcome.
    pub fn uncertain(&self) -> bool {
        match self.phase {
            CommitPhase::Publish if self.published.is_none() => self.error.uncertain(),
            _ => self.error.locally_uncertain(),
        }
    }
    /// Whether it is known that nothing was published: it failed before the
    /// Publish phase, or the publication was refused. What is left is local.
    pub fn unpublished(&self) -> bool {
        self.published.is_none() && (self.phase != CommitPhase::Publish || !self.error.uncertain())
    }
}
impl fmt::Display for CommitFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Store Commit at {:?}: {:?}", self.phase, self.error)
    }
}
impl std::error::Error for CommitFailure {}

impl PortError {
    /// A definite refusal for a lane or lock wait: a lock timeout, a busy lane
    /// or another live operation.
    pub(crate) fn is_busy(&self) -> bool {
        match self {
            Self::History(error) => history_busy(error),
            Self::Storage(error) => matches!(error, StorageError::Busy),
            _ => false,
        }
    }
}
fn history_busy(error: &HistoryError) -> bool {
    matches!(error.cause(), HistoryError::Busy | HistoryError::BusyOp(_))
}
impl CommitError {
    /// [`PortError::is_busy`], whichever of the Commit's Store calls met it.
    pub(crate) fn is_busy(&self) -> bool {
        match self {
            Self::History(error) => history_busy(error),
            Self::Content { provider, .. } => provider.as_ref().is_some_and(|port| port.is_busy()),
            Self::Storage(StorageError::Busy)
            | Self::Construction {
                storage: StorageError::Busy,
                ..
            } => true,
            _ => false,
        }
    }

    pub fn uncertain(&self) -> bool {
        match self {
            Self::Storage(error) => error.is_unknown_outcome(),
            Self::Construction { original, storage } => {
                storage.is_unknown_outcome()
                    || (!matches!(original.as_ref(), Self::Content { provider: None, .. })
                        && original.uncertain())
            }
            Self::Content { error, provider } => provider.as_ref().map_or_else(
                || {
                    matches!(
                        error,
                        ContentError::ProviderFailure { .. } | ContentError::OutputRejected
                    )
                },
                |e| match e.as_ref() {
                    PortError::Storage(e) => e.is_unknown_outcome(),
                    PortError::History(e) => e.unknown(),
                    PortError::Poisoned => true,
                    PortError::ConcurrentDemand => false,
                    PortError::ReadAdmission(error) => {
                        matches!(error, crate::store::ReadAdmissionError::Poisoned)
                    }
                },
            ),
            Self::History(error) => error.unknown(),
            Self::Owner(error) => owner_uncertain(error),
            Self::Workspace(WorkspaceError::BindingPoisoned) => true,
            Self::Workspace(WorkspaceError::Service(_)) => true,
            Self::Workspace(WorkspaceError::Overlay(
                layerfs_overlay::OverlayError::Uncertain { .. }
                | layerfs_overlay::OverlayError::Broken,
            )) => true,
            _ => false,
        }
    }
}
impl CommitError {
    /// Uncertainty about local state alone: the overlay engine, an owner job
    /// or the Workspace binding. A Store, Content or History failure is not
    /// here: before publication it cannot have changed history.
    pub fn locally_uncertain(&self) -> bool {
        match self {
            Self::Construction { original, .. } => original.locally_uncertain(),
            Self::Content {
                provider: Some(provider),
                ..
            } => matches!(
                provider.as_ref(),
                PortError::Poisoned
                    | PortError::ReadAdmission(crate::store::ReadAdmissionError::Poisoned)
            ),
            Self::Owner(error) => owner_uncertain(error),
            Self::Workspace(
                WorkspaceError::BindingPoisoned
                | WorkspaceError::Service(_)
                | WorkspaceError::Overlay(
                    layerfs_overlay::OverlayError::Uncertain { .. }
                    | layerfs_overlay::OverlayError::Broken,
                ),
            ) => true,
            _ => false,
        }
    }
}
impl From<ContentError> for CommitError {
    fn from(error: ContentError) -> Self {
        Self::Content {
            error,
            provider: None,
        }
    }
}
impl From<StorageError> for CommitError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}
impl From<WorkspaceError> for CommitError {
    fn from(error: WorkspaceError) -> Self {
        Self::Workspace(error)
    }
}
/// The exact original cause a Workspace service port carried, as the product
/// type it is: an owner job, the Store provider's failure, or a typed History
/// failure. A definite pre-effect History refusal (a `Busy` admission, for
/// one) must keep its own class here, so it is never read as an unknown
/// outcome (#647). Anything else stays a Workspace service failure.
pub fn service_cause(
    service: Box<dyn std::error::Error + Send + Sync>,
    label: ContentError,
) -> Result<CommitError, Box<dyn std::error::Error + Send + Sync>> {
    match service.downcast::<OwnerError>() {
        Ok(owner) => Ok(CommitError::Owner(*owner)),
        Err(other) => match other.downcast::<Arc<PortError>>() {
            Ok(port) => Ok(CommitError::Content {
                error: label,
                provider: Some(*port),
            }),
            Err(other) => match other.downcast::<HistoryError>() {
                Ok(history) => Ok(CommitError::History(*history)),
                Err(other) => Err(other),
            },
        },
    }
}
pub fn owner_uncertain(error: &OwnerError) -> bool {
    match error {
        OwnerError::Unattempted { .. } => false,
        OwnerError::Attempted(failure) => owner_uncertain(&failure.cause),
        OwnerError::Retained(cause) => owner_uncertain(cause),
        OwnerError::Overlay(
            layerfs_overlay::OverlayError::Uncertain { .. } | layerfs_overlay::OverlayError::Broken,
        ) => true,
        OwnerError::WorkspacePanicked(_) => true,
        OwnerError::Workspace(error) | OwnerError::Install { cause: error, .. } => matches!(
            error.as_ref(),
            WorkspaceError::Overlay(
                layerfs_overlay::OverlayError::Uncertain { .. }
                    | layerfs_overlay::OverlayError::Broken
            ) | WorkspaceError::BindingPoisoned
                | WorkspaceError::Service(_)
        ),
        _ => false,
    }
}
