//! Coherent control metadata and a separately scoped indexed engine observation.
use super::super::{registry::bound, Failure, Service, Success};
use layerfs_protocol::daemon::{
    ControlCode, LocalObservation, Reply, WorkspaceStatus, WorkspaceToken,
};
impl Service {
    pub(crate) fn status(&self, token: WorkspaceToken) -> Result<Success, Failure> {
        let (workspace, binding, activity, published, kernel, broken, retired) = {
            let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
            let value = match bound(&entries, token) {
                Ok(value) => value,
                Err(missing @ Failure::Rejected(ControlCode::Missing, _)) => {
                    drop(entries);
                    // The final request or receipt may still pin a retired
                    // file. A stale tuple was never this owner's generation.
                    return Err(
                        match self.owner.observe_cleanup(
                            None,
                            token.namespace,
                            token.workspace.to_bytes(),
                        ) {
                            Ok(true)
                            | Err(layerfs_store_service::OwnerError::Overlay(
                                layerfs_overlay::OverlayError::Stale,
                            )) => missing,
                            Ok(false) => {
                                Failure::Rejected(ControlCode::Busy, "Workspace cleanup pending")
                            }
                            Err(error) => Failure::Owner(error),
                        },
                    );
                }
                Err(other) => return Err(other),
            };
            (
                value.workspace.clone(),
                value.snapshot.clone(),
                value.activity(),
                value.published.clone(),
                (self.kernel.is_some() || self.export.is_some()).then(|| value.mount_status()),
                value
                    .broken()
                    .or_else(|| match value.activity() {
                        layerfs_protocol::daemon::Activity::LocalFailure => {
                            Some("Commit could not be installed safely".into())
                        }
                        layerfs_protocol::daemon::Activity::Uncertain => {
                            Some("Commit outcome is unknown".into())
                        }
                        _ => None,
                    })
                    .map(|cause| super::super::kernel::bounded(&cause)),
                value.retirement.is_some(),
            )
        };
        let observed = (!retired).then(|| {
            self.job(
                workspace.route(),
                |job_client: &crate::OwnerClient, job_route| job_client.observe_state(job_route),
            )
        });
        let (local, observation_failure) = match observed {
            None => (
                None,
                Some(Box::new(Failure::Rejected(
                    layerfs_protocol::daemon::ControlCode::Missing,
                    "Workspace revoked; local observation unavailable",
                ))),
            ),
            Some(Ok(state)) => (
                Some(LocalObservation {
                    base_root: state.base_root,
                    dirty_inodes: state.uncommitted().0,
                    dirty_directory_entries: state.uncommitted().1,
                }),
                None,
            ),
            Some(Err(error)) => (None, Some(Box::new(error))),
        };
        Ok(Success {
            reply: Reply::Status(Box::new(WorkspaceStatus {
                token,
                binding,
                activity,
                published,
                local,
                broken,
                kernel,
            })),
            commit: None,
            observation_failure,
            kernel: None,
        })
    }
}
