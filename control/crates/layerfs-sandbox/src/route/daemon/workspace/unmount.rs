//! Logical terminal control through the existing daemon lifetime owner.
use super::WorkspaceApi;
use crate::OperationFailure;
use layerfs_protocol::daemon::{CommitKnowledge, ForceUnmounted, Reply, Request, WorkspaceToken};

/// The answer to a destructive unmount.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Unmounted {
    /// Closed.
    Closed,
    /// Logical close without a forced kernel receipt, preserving Commit knowledge.
    ClosedWithCommit(CommitKnowledge),
    /// Logical detach with a worker still holding resources.
    Pending(CommitKnowledge),
    /// A forced kernel teardown with its full receipt.
    Forced(Box<ForceUnmounted>),
}

impl WorkspaceApi<'_> {
    /// A failed Attach can only be reported released after a confirmed Close.
    pub fn release_unattached(
        &mut self,
        token: WorkspaceToken,
    ) -> Result<(), Box<OperationFailure>> {
        let request = Request::ReleaseUnattached(token);
        match self.exchange(request.clone())? {
            Reply::Unmounted(closed, CommitKnowledge::Absent) if closed == token => Ok(()),
            reply => Err(OperationFailure::unexpected(request, reply)),
        }
    }

    /// Resume only a definite refusal of the already detached generation.
    pub fn resume_release(
        &mut self,
        token: WorkspaceToken,
    ) -> Result<Unmounted, Box<OperationFailure>> {
        self.terminal_reply(Request::ResumeRelease(token), token)
    }

    /// Close admission for this generation before signalling commands.
    /// An exact-token repeated revocation cannot repeat an abort or detach.
    pub fn revoke_for_unmount(
        &mut self,
        token: WorkspaceToken,
    ) -> Result<u64, Box<OperationFailure>> {
        let request = Request::RevokeForUnmount(token);
        match self.exchange(request.clone())? {
            Reply::Revoked(revoked, ticket) if revoked == token => Ok(ticket),
            reply => Err(OperationFailure::unexpected(request, reply)),
        }
    }

    /// A later revocation invalidates every earlier ticket.
    pub fn detach_revoked(
        &mut self,
        token: WorkspaceToken,
        ticket: u64,
    ) -> Result<Unmounted, Box<OperationFailure>> {
        self.terminal_reply(Request::DetachRevoked(token, ticket), token)
    }

    fn terminal_reply(
        &mut self,
        request: Request,
        token: WorkspaceToken,
    ) -> Result<Unmounted, Box<OperationFailure>> {
        match self.exchange(request.clone())? {
            Reply::UnmountPending(closed, commit) if closed == token => {
                Ok(Unmounted::Pending(commit))
            }
            Reply::ForceUnmounted(closed) => Ok(Unmounted::Forced(closed)),
            // An entry with no kernel connection is only closed logically
            // (#538): there are no abort/detach facts to report.
            Reply::Unmounted(closed, CommitKnowledge::Absent) if closed == token => {
                Ok(Unmounted::Closed)
            }
            Reply::Unmounted(closed, commit) if closed == token => {
                Ok(Unmounted::ClosedWithCommit(commit))
            }
            reply => Err(OperationFailure::unexpected(request, reply)),
        }
    }
}
