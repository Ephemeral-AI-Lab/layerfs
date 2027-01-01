//! A mount of a Branch by its id, which only tests send: a call names its
//! project and Branch ([`WorkspaceApi::mount_named`]).
#![allow(dead_code)]
use layerfs_history::{BranchId, WorkspaceId};
use layerfs_protocol::daemon::{BindTarget, MountOptions, Reply, Request};
use layerfs_sandbox::{BoundWorkspace, MountedWorkspace, OperationFailure, WorkspaceApi};

type Result<T> = std::result::Result<T, Box<OperationFailure>>;

pub trait ById {
    /// One Mount request of `branch`, on a daemon that serves the kernel.
    fn mount(&mut self, workspace: WorkspaceId, branch: BranchId) -> Result<MountedWorkspace>;
    /// The same on a daemon assembled without kernel serving, which binds.
    fn bind(&mut self, workspace: WorkspaceId, branch: BranchId) -> Result<BoundWorkspace>;
}

impl ById for WorkspaceApi<'_> {
    fn mount(&mut self, workspace: WorkspaceId, branch: BranchId) -> Result<MountedWorkspace> {
        let request = request(self, workspace, branch);
        match self.exchange(request.clone())? {
            Reply::Mounted {
                token,
                binding,
                ready: Some(ready),
            } => Ok(MountedWorkspace {
                bound: BoundWorkspace { token, binding },
                ready: *ready,
            }),
            reply => Err(OperationFailure::unexpected(request, reply)),
        }
    }

    fn bind(&mut self, workspace: WorkspaceId, branch: BranchId) -> Result<BoundWorkspace> {
        let request = request(self, workspace, branch);
        match self.exchange(request.clone())? {
            Reply::Mounted { token, binding, .. } => Ok(BoundWorkspace { token, binding }),
            reply => Err(OperationFailure::unexpected(request, reply)),
        }
    }
}

fn request(api: &WorkspaceApi<'_>, workspace: WorkspaceId, branch: BranchId) -> Request {
    Request::Mount {
        workspace,
        target: BindTarget::Id(branch),
        place: api.place.clone(),
        options: MountOptions {
            writeback: api.writeback,
            name: None,
            target: api.target.clone(),
            allow_other: api.allow_other,
        },
    }
}
