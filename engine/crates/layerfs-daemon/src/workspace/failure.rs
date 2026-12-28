//! Preserve original failure knowledge while sending a bounded control summary.
use super::Failure;
use layerfs_history::{error::MovedState, HistoryError};
use layerfs_overlay::OverlayError;
use layerfs_protocol::daemon::{ControlCode, ControlRefusal};
use layerfs_storage::StorageError;
use layerfs_store_service::{
    store::{owner_uncertain, BindError, CommitError, PortError},
    OwnerError,
};
impl Failure {
    /// The wire form of this failure: the refusal its caller is answered.
    pub fn wire(&self) -> ControlRefusal {
        let (code, moved, phase, detail, published) = match self {
            Self::Custody(refusal) => return refusal.as_ref().clone(),
            Self::Rejected(code, detail) => {
                (*code, None, "admission".into(), (*detail).into(), None)
            }
            Self::Kernel(failed) => (
                failed.code,
                None,
                failed.phase.into(),
                super::kernel::bounded(&failed.detail),
                None,
            ),
            Self::Retained(custody) => (
                ControlCode::Unknown,
                None,
                "kernel teardown".into(),
                custody.detail.clone(),
                None,
            ),
            Self::Poisoned => (
                ControlCode::Unknown,
                None,
                "registry".into(),
                "control owner poisoned".into(),
                None,
            ),
            Self::History(error) => {
                let (code, moved) = history(error);
                (code, moved, "history".into(), error.to_string(), None)
            }
            Self::Workspace(error) => (
                ControlCode::Unknown,
                None,
                "binding".into(),
                error.to_string(),
                None,
            ),
            Self::Owner(error) => (
                owner(error),
                None,
                "owner submission".into(),
                owner_detail(error),
                None,
            ),

            Self::Bind(failed) => {
                let (code, moved, detail) = match &failed.error {
                    BindError::Cleanup { cause, .. } => {
                        (port(Some(cause), false), None, cause.to_string())
                    }
                    BindError::History(error) => {
                        let (code, moved) = history(error);
                        (code, moved, error.to_string())
                    }
                    BindError::Read(error) => {
                        (port(Some(error.as_ref()), false), None, error.to_string())
                    }
                    BindError::MissingBranch(id) => {
                        (ControlCode::Missing, None, format!("Branch {id} missing"))
                    }
                    BindError::NoSuchProject(name) => (
                        ControlCode::Missing,
                        None,
                        format!("project {name} missing"),
                    ),
                    BindError::NoSuchBranch(name) => {
                        (ControlCode::Missing, None, format!("Branch {name} missing"))
                    }
                    BindError::Owner(error) => (owner(error), None, owner_detail(error)),

                    BindError::Content { error, provider } => (
                        port(
                            provider.as_deref(),
                            matches!(error, layerfs_content::ContentError::ProviderFailure { .. }),
                        ),
                        None,
                        error.to_string(),
                    ),
                };
                (
                    code,
                    moved,
                    format!("bind {:?}", failed.phase),
                    detail,
                    None,
                )
            }
            Self::Commit(failed) => {
                let (mut code, moved, mut detail) = commit(&failed.error);
                // Before publication only local uncertainty is unknown: a
                // Store or Content failure there is a definite refusal.
                if code == ControlCode::Unknown && !failed.uncertain() {
                    code = ControlCode::Failed;
                }
                // A settled failure whose reader or owner was not released
                // still leaves custody; the reply must not read as settled.
                if code != ControlCode::Unknown
                    && failed
                        .namespace
                        .as_ref()
                        .is_some_and(|kept| kept.retained())
                {
                    code = ControlCode::Unknown;
                    detail = format!("captured namespace custody retained after: {detail}");
                }
                // A definite failure with no publication whose local
                // resolution is not known done keeps the capture: the
                // registry records it uncertain, and so must the reply.
                if code != ControlCode::Unknown
                    && failed.published.is_none()
                    && !failed.locally_settled
                {
                    code = ControlCode::Unknown;
                    detail = format!("Commit custody retained after: {detail}");
                }
                // A writeback mount's kernel referenced a file the merge
                // changed only after the publication: the install waits.
                if failed.published.is_some()
                    && matches!(failed.error, CommitError::LiveConflict { .. })
                {
                    detail = format!(
                        "published, not installed: the kernel references a file the merge changed; the Workspace installs it at a later Commit once released ({detail})"
                    );
                }
                // Only a moved-head answer carries the moved state; the
                // rewritten reply keeps it in its detail text alone.
                let moved = moved.filter(|_| code == ControlCode::HeadMoved);
                (
                    code,
                    moved,
                    format!("Commit {:?}", failed.phase),
                    super::kernel::bounded(&detail),
                    failed.published.clone(),
                )
            }
            Self::After {
                phase,
                cause,
                original,
            } => {
                let mut refusal = cause.wire();
                refusal.phase = (*phase).into();
                refusal.published = original
                    .commit
                    .as_ref()
                    .and_then(|commit| commit.history.clone())
                    .or(refusal.published);
                return refusal;
            }
        };
        ControlRefusal {
            code,
            moved,
            phase,
            detail,
            published,
        }
    }
    /// True when this failure itself carries unresolved custody. Retained
    /// kernel custody stays in the registry entry, not in the reply's carrier.
    pub(crate) fn uncertain(&self) -> bool {
        !matches!(self, Self::Retained(_)) && self.wire().code == ControlCode::Unknown
    }
}
fn history(error: &HistoryError) -> (ControlCode, Option<MovedState>) {
    match error.cause() {
        HistoryError::Busy => (ControlCode::Busy, None),
        HistoryError::MountsActive(_) | HistoryError::BusyOp(_) => (ControlCode::Busy, None),
        HistoryError::Unresolved(_) => (ControlCode::Unknown, None),
        HistoryError::HeadMoved(value) => (ControlCode::HeadMoved, Some(**value)),
        HistoryError::UnknownOutcome | HistoryError::UnknownOutcomeOp(_) => {
            (ControlCode::Unknown, None)
        }
        HistoryError::Missing(_) => (ControlCode::Missing, None),
        HistoryError::InvalidInput(_) => (ControlCode::Invalid, None),
        HistoryError::Capacity(_) => (ControlCode::Capacity, None),
        _ => (ControlCode::Failed, None),
    }
}
fn storage(error: &StorageError) -> ControlCode {
    if error.is_unknown_outcome() {
        ControlCode::Unknown
    } else if matches!(error, StorageError::Busy) {
        ControlCode::Busy
    } else if error.is_capacity_refusal() {
        ControlCode::Capacity
    } else {
        ControlCode::Failed
    }
}
fn port(error: Option<&PortError>, opaque: bool) -> ControlCode {
    match error {
        Some(PortError::Storage(error)) => storage(error),
        Some(PortError::History(error)) => history(error).0,
        Some(PortError::Poisoned) => ControlCode::Unknown,
        Some(PortError::ConcurrentDemand) => ControlCode::Busy,
        Some(PortError::ReadAdmission(error)) => match error {
            crate::store::ReadAdmissionError::Capacity => ControlCode::Capacity,
            crate::store::ReadAdmissionError::Poisoned => ControlCode::Unknown,
            _ => ControlCode::Failed,
        },
        None if opaque => ControlCode::Unknown,
        None => ControlCode::Failed,
    }
}
fn commit(error: &CommitError) -> (ControlCode, Option<MovedState>, String) {
    if let CommitError::History(error) = error {
        let (code, moved) = history(error);
        return (code, moved, error.to_string());
    }
    let code = if error.uncertain() {
        ControlCode::Unknown
    } else {
        match error {
            CommitError::InFlight => ControlCode::Busy,
            CommitError::Storage(error) | CommitError::Construction { storage: error, .. } => {
                storage(error)
            }
            CommitError::Owner(error) => owner(error),
            // The live view changed what the merge changed: nothing was
            // published and the next Commit takes it.
            CommitError::LiveConflict { .. } => ControlCode::Busy,
            // The next Commit decides the file before the lane.
            CommitError::LaneText { .. } => ControlCode::Busy,
            _ => ControlCode::Failed,
        }
    };
    let detail = match error {
        CommitError::Storage(error) | CommitError::Construction { storage: error, .. } => {
            error.to_string()
        }
        CommitError::Content { error, .. } => error.to_string(),
        CommitError::Owner(error) => owner_detail(error),
        CommitError::Workspace(error) => error.to_string(),
        CommitError::InFlight => "Commit already active".into(),
        CommitError::Context(reason) => (*reason).into(),
        CommitError::History(error) => error.to_string(),
        CommitError::Markers(paths) => format!("{} files still hold conflict markers", paths.len()),
        CommitError::LocalFileLoss { serial, path } => format!(
            "LocalFileLoss: automatic merge would remove the last name of an unpublished local file (inode {serial}{}). Nothing was published or installed. Keep the Workspace mounted and save the file separately.",
            path.as_ref().map_or(String::new(), |p|format!(", {p:?}"))
        ),
        CommitError::LiveConflict { paths } => format!(
            "files changed during the Commit overlap what the merge changed{}; nothing was published, commit again",
            match paths.first() {
                Some(path) => format!(" ({path}, {} in all named)", paths.len()),
                None => String::new(),
            }
        ),
        CommitError::LaneMerge { paths, limit } => {
            format!("the head moved again by more than {limit} paths ({paths}) after the merge")
        }
        CommitError::LaneText { bytes, limit } => format!(
            "the head moved again after the merge and changed a file this Commit changed too, \
             with a version of {bytes} bytes, more than the {limit} the publication lane merges line by line; \
             nothing was published, commit again and the merge before the lane decides it"
        ),
    };
    (code, None, detail)
}
fn owner(error: &OwnerError) -> ControlCode {
    if owner_uncertain(error) {
        return ControlCode::Unknown;
    }
    match error {
        OwnerError::Unattempted { cause, .. } => owner(cause),
        OwnerError::Attempted(failure) => owner(&failure.cause),
        OwnerError::AdmissionFull => ControlCode::Capacity,
        OwnerError::InvalidAdmission => ControlCode::Invalid,
        OwnerError::Overlay(
            OverlayError::CaptureInFlight
            | OverlayError::Consolidating
            | OverlayError::ReplyAttemptsPending
            | OverlayError::BaseSourcesPending
            | OverlayError::RenamedWhileOpen,
        ) => ControlCode::Busy,
        OwnerError::Overlay(OverlayError::Missing | OverlayError::Closed) => ControlCode::Missing,
        OwnerError::Overlay(OverlayError::Stale | OverlayError::Invalid(_)) => ControlCode::Invalid,
        _ => ControlCode::Failed,
    }
}
fn owner_detail(error: &OwnerError) -> String {
    match error {
        OwnerError::Unattempted { cause, .. } => owner_detail(cause),
        OwnerError::Attempted(failure) => owner_detail(&failure.cause),
        OwnerError::Install { cause, .. } => cause.to_string(),
        OwnerError::Overlay(OverlayError::RenamedWhileOpen) => "a file open for writing was renamed or linked while the Commit wrote out cached data; nothing was published, commit again".into(),
        other => other.to_string(),
    }
}
