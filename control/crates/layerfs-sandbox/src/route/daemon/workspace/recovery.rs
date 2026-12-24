//! Original component controls and read-only lost-reply recovery.
use crate::{BoundWorkspace, OperationFailure, WorkspaceApi};
use layerfs_history::{BranchId, WorkspaceId};
use layerfs_protocol::daemon::{
    CleanupObservation, ReadyMount, Reply, Request, WorkspaceStatus, WorkspaceToken,
};
impl WorkspaceApi<'_> {
    /// Prepares one logical Store/engine binding once. This is not a kernel mount.
    /// Lost delivery keeps the original request/unknown, with no automatic rebind.
    pub fn bind(
        &mut self,
        workspace: WorkspaceId,
        branch: BranchId,
    ) -> Result<BoundWorkspace, Box<OperationFailure>> {
        let request = if self.place.known() {
            Request::MountPlaced {
                workspace,
                branch,
                place: self.place.clone(),
            }
        } else {
            Request::Mount { workspace, branch }
        };
        match self.exchange(request.clone())? {
            Reply::Bound { token, binding } => Ok(BoundWorkspace { token, binding }),
            reply => Err(OperationFailure::unexpected(request, reply)),
        }
    }
    /// [`Self::bind`] of Branch `branch` of project `project`, found by the
    /// daemon on the Workspace's own Store reader (#64). A missing project or
    /// Branch is the daemon's `SdkRefused` answer, kept as it came.
    pub(crate) fn bind_named(
        &mut self,
        workspace: WorkspaceId,
        project: &str,
        branch: &str,
    ) -> Result<BoundWorkspace, Box<OperationFailure>> {
        let request = if self.place.known() {
            Request::MountNamedPlaced {
                workspace,
                project: project.to_owned(),
                branch: branch.to_owned(),
                place: self.place.clone(),
            }
        } else {
            Request::MountNamed {
                workspace,
                project: project.to_owned(),
                branch: branch.to_owned(),
            }
        };
        match self.exchange(request.clone())? {
            Reply::Bound { token, binding } => Ok(BoundWorkspace { token, binding }),
            reply => Err(OperationFailure::unexpected(request, reply)),
        }
    }
}

impl WorkspaceApi<'_> {
    /// Attaches one bound Workspace once. Ready means the kernel mount exists,
    /// the handshake completed and every receive loop is serving. A lost reply
    /// leaves the outcome unknown; observe it with `locate`, never by replay.
    /// A channel [`Self::with_writeback`] sends [`Request::AttachWith`]; its
    /// `Unsupported` refusal is the daemon's `SdkRefused` answer, kept as it
    /// came.
    pub fn attach(&mut self, token: WorkspaceToken) -> Result<ReadyMount, Box<OperationFailure>> {
        self.attach_at(token, None)
    }
    /// [`Self::attach`] at the mount home's folder `name` (#846).
    pub fn attach_named(
        &mut self,
        token: WorkspaceToken,
        name: &str,
    ) -> Result<ReadyMount, Box<OperationFailure>> {
        self.attach_at(token, Some(name.to_owned()))
    }
    /// The one attach request. Without writeback, a target or
    /// `allow_other` it is the request a channel that never asked for them
    /// sends.
    fn attach_at(
        &mut self,
        token: WorkspaceToken,
        name: Option<String>,
    ) -> Result<ReadyMount, Box<OperationFailure>> {
        let with = self.writeback || self.io_uring || self.target.is_some() || self.allow_other;
        let request = match (with, name) {
            (true, name) => Request::AttachWith {
                io_uring: self.io_uring,
                token,
                writeback: self.writeback,
                name,
                target: self.target.clone(),
                allow_other: self.allow_other,
            },
            (false, Some(name)) => Request::AttachNamed { token, name },
            (false, None) => Request::Attach(token),
        };
        match self.exchange(request.clone())? {
            Reply::Ready(ready) => Ok(*ready),
            reply => Err(OperationFailure::unexpected(request, reply)),
        }
    }
    /// Observes one incarnation by identity alone, for a caller whose binding
    /// or attachment acknowledgement was lost. It binds and attaches nothing.
    pub fn locate(
        &mut self,
        workspace: WorkspaceId,
    ) -> Result<WorkspaceStatus, Box<OperationFailure>> {
        let request = Request::Locate(workspace);
        match self.exchange(request.clone())? {
            Reply::Located(status) => Ok(*status),
            reply => Err(OperationFailure::unexpected(request, reply)),
        }
    }
}

impl WorkspaceApi<'_> {
    /// Observes one allocated namespace once, including after its control
    /// binding was removed. Gone is physical retirement, distinct from Unmounted.
    pub fn cleanup(
        &mut self,
        token: WorkspaceToken,
    ) -> Result<CleanupObservation, Box<OperationFailure>> {
        let request = Request::Cleanup(token);
        match self.exchange(request.clone())? {
            Reply::Cleanup { state, .. } => Ok(state),
            reply => Err(OperationFailure::unexpected(request, reply)),
        }
    }
}
