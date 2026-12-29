//! Transient observations of already-owned service state; no ownership job.
use super::super::Service;
use super::super::{registry::bound, Failure};
use layerfs_protocol::daemon::{Reply, Request, WorkspaceToken};
use std::sync::Arc;

impl Service {
    pub(crate) fn operator_workspace(
        &self,
        directory: &str,
    ) -> Result<Arc<crate::store::BoundWorkspace>, Failure> {
        let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        entries
            .values()
            .find_map(|entry| match entry {
                super::super::registry::Entry::Bound(value)
                    if value.retirement.is_none()
                        && value.activity() != layerfs_protocol::daemon::Activity::Closing
                        && value
                            .kernel
                            .block()
                            .ready
                            .as_ref()
                            .is_some_and(|ready| ready.directory == directory) =>
                {
                    Some(value.workspace.clone())
                }
                _ => None,
            })
            .ok_or(Failure::Rejected(
                layerfs_protocol::daemon::ControlCode::Missing,
                "Workspace path absent",
            ))
    }

    /// Sample only the generation selected for this call. A replacement
    /// at the same path must never supply the old generation's activity.
    pub(crate) fn operator_activity(
        &self,
        workspace: &Arc<crate::store::BoundWorkspace>,
    ) -> Option<(layerfs_protocol::daemon::Activity, &'static str, i64)> {
        let entries = self.entries.lock().ok()?;
        let super::super::registry::Entry::Bound(value) = entries.get(&workspace.identity())?
        else {
            return None;
        };
        Arc::ptr_eq(&value.workspace, workspace).then_some((
            value.activity(),
            value.phase(),
            value.since_ms,
        ))
    }

    pub(crate) fn observed_store(&self) -> Arc<crate::store::Store> {
        self.store.clone()
    }
    pub(crate) fn observed_overlay(
        &self,
        token: WorkspaceToken,
    ) -> Result<crate::OwnerClient, Failure> {
        let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        let binding = bound(&entries, token)?;
        if binding.retirement.is_some() {
            return Err(Failure::Rejected(
                layerfs_protocol::daemon::ControlCode::Missing,
                "Workspace revoked",
            ));
        }
        let workspace = binding.workspace.clone();
        drop(entries);
        workspace
            .operation()
            .map(|operation| operation.overlay().clone())
            .map_err(Failure::Workspace)
    }
    #[cfg(target_os = "linux")]
    pub(crate) fn observed_kernel(
        &self,
        token: WorkspaceToken,
    ) -> Result<Option<layerfs_fuse::session::SessionObserver>, Failure> {
        use super::super::kernel::Kernel;
        let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        let binding = bound(&entries, token)?;
        Ok(match &binding.kernel {
            Kernel::Ready(attached) => Some(attached.session.observer()),
            Kernel::Leaving(leaving) => Some(leaving.observer.clone()),
            Kernel::Unattached
            | Kernel::Attaching
            | Kernel::Exported(_)
            | Kernel::ExportLeaving(_)
            | Kernel::ExportKept(_) => None,
        })
    }
}

pub(crate) fn request_token(request: &Request) -> Option<WorkspaceToken> {
    match request {
        #[cfg(windows)]
        Request::WindowsNfs(control) => Some(control.token),
        #[cfg(windows)]
        Request::WindowsCommit(value) => Some(value.control.token),
        Request::Commit(control) | Request::CommitAttempt(control, _) => Some(control.token),
        Request::Status(token)
        | Request::Attach(token)
        | Request::AttachNamed { token, .. }
        | Request::AttachWith { token, .. }
        | Request::Drain(token)
        | Request::DetachRevoked(token, _)
        | Request::ResumeRelease(token)
        | Request::ReleaseUnattached(token)
        | Request::RevokeForUnmount(token) => Some(*token),
        _ => None,
    }
}
pub(crate) fn reply_token(reply: &Reply) -> Option<WorkspaceToken> {
    match reply {
        Reply::Bound { token, .. } | Reply::Unmounted(token) | Reply::Drained(token) => {
            Some(*token)
        }
        Reply::Revoked(token, _)
        | Reply::UnmountPending(token, _)
        | Reply::UnmountedWithCommit(token, _) => Some(*token),
        Reply::Status(value) | Reply::Located(value) => Some(value.token),
        #[cfg(windows)]
        Reply::WindowsNfs(value) => Some(value.token),
        Reply::Ready(value) => Some(value.token),
        Reply::Retained(value) => Some(value.token),
        Reply::ForceUnmounted(value) => Some(value.token),
        _ => None,
    }
}
