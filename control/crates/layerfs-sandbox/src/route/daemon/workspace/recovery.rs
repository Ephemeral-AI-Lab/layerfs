//! Headless binding helper for daemons assembled without kernel serving.
use crate::{BoundWorkspace, OperationFailure, WorkspaceApi};
use layerfs_history::{BranchId, WorkspaceId};
use layerfs_protocol::daemon::{BindTarget, MountOptions, Reply, Request};
impl WorkspaceApi<'_> {
    /// Sends one [`Request::Mount`] and returns the binding (used by tests
    /// against headless daemons assembled without FUSE or NFS serving).
    pub fn bind(
        &mut self,
        workspace: WorkspaceId,
        branch: BranchId,
    ) -> Result<BoundWorkspace, Box<OperationFailure>> {
        let request = Request::Mount {
            workspace,
            target: BindTarget::Id(branch),
            place: self.place.clone(),
            options: MountOptions {
                writeback: self.writeback,
                name: None,
                target: self.target.clone(),
                allow_other: self.allow_other,
            },
        };
        match self.exchange(request.clone())? {
            Reply::Mounted { token, binding, .. } => Ok(BoundWorkspace { token, binding }),
            reply => Err(OperationFailure::unexpected(request, reply)),
        }
    }
}
