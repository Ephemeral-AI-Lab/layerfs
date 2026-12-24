//! Hidden original-channel access for recovery, diagnostics and external proofs.
pub use super::exchange::{Control, ControlCause, ControlFailure, ControlPhase};
use crate::{BoundWorkspace, OperationFailure, WorkspaceApi};
use layerfs_history::{BranchId, WorkspaceId};
pub use layerfs_project::store::install;
use layerfs_protocol::{
    daemon::{CleanupObservation, MountPlace, ReadyMount, WorkspaceStatus, WorkspaceToken},
    duplex::Connection,
};
use std::ops::{Deref, DerefMut};

/// Diagnostic facade over the same operation owner, without channel policy changes.
pub struct InternalWorkspaceApi<'a>(WorkspaceApi<'a>);
/// Borrows an original channel without reconnecting or resetting correlation.
pub fn workspace(control: &mut Control) -> InternalWorkspaceApi<'_> {
    InternalWorkspaceApi(WorkspaceApi {
        control,
        place: MountPlace::default(),
        writeback: false,
        io_uring: false,
        target: None,
        allow_other: false,
    })
}
impl<'a> Deref for InternalWorkspaceApi<'a> {
    type Target = WorkspaceApi<'a>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl DerefMut for InternalWorkspaceApi<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}
impl InternalWorkspaceApi<'_> {
    /// Gives a mount through this channel the place it belongs to (its
    /// Sandbox, machine and the generation its record named, when known); a
    /// mount then registers them beside its Workspace.
    #[must_use]
    pub fn placed(mut self, place: MountPlace) -> Self {
        self.0.place = place;
        self
    }
    /// Mounts through this channel ask for the kernel's writeback cache
    /// when `writeback` ([`WorkspaceApi::with_writeback`]).
    #[must_use]
    pub fn with_writeback(mut self, writeback: bool) -> Self {
        self.0.writeback = writeback;
        self
    }
    /// Mounts through this channel use FUSE-over-io_uring when `io_uring`.
    #[must_use]
    pub fn with_io_uring(mut self, io_uring: bool) -> Self {
        self.0.io_uring = io_uring;
        self
    }
    /// Mounts through this channel ask for `allow_other` when
    /// `allow_other` ([`WorkspaceApi::with_allow_other`]).
    #[must_use]
    pub fn with_allow_other(mut self, allow_other: bool) -> Self {
        self.0.allow_other = allow_other;
        self
    }
    /// Mounts through this channel attach at `target` when given
    /// ([`WorkspaceApi::at_target`]).
    #[must_use]
    pub fn at_target(mut self, target: Option<String>) -> Self {
        self.0.target = target;
        self
    }
    /// Original logical bind for component proofs; kernel mount still uses both steps.
    pub fn bind(
        &mut self,
        workspace: WorkspaceId,
        branch: BranchId,
    ) -> Result<BoundWorkspace, Box<OperationFailure>> {
        self.0.bind(workspace, branch)
    }
    /// Original attachment for separately acknowledged ownership proofs.
    pub fn attach(&mut self, token: WorkspaceToken) -> Result<ReadyMount, Box<OperationFailure>> {
        self.0.attach(token)
    }
    /// Observes a lost mount acknowledgement without replay.
    pub fn locate(
        &mut self,
        workspace: WorkspaceId,
    ) -> Result<WorkspaceStatus, Box<OperationFailure>> {
        self.0.locate(workspace)
    }
    /// Observes automatic local physical reclamation once.
    pub fn cleanup(
        &mut self,
        token: WorkspaceToken,
    ) -> Result<CleanupObservation, Box<OperationFailure>> {
        self.0.cleanup(token)
    }
}
/// Transfers the original terminal connection only for its fence proof.
pub fn into_connection(control: Control) -> Connection {
    control.into_connection()
}

/// Transfers a started daemon, its original channel and admitted command identity.
#[cfg(unix)]
pub fn split_provider(
    sandbox: crate::ProviderSandbox,
) -> (Box<crate::Daemon>, Control, crate::CommandIdentity) {
    (sandbox.runtime, sandbox.control, sandbox.command_identity)
}
