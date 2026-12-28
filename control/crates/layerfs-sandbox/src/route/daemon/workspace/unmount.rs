//! Logical terminal control through the existing daemon lifetime owner.
use super::WorkspaceApi;
use crate::OperationFailure;
use layerfs_protocol::daemon::{
    CommitKnowledge, DirtyReport, ForcedOutcome, Reply, Request, UnmountControl, WorkspaceToken,
};

/// The answer to a normal or forced unmount.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Unmounted {
    /// Closed.
    Closed,
    /// Logical close without a forced kernel receipt, preserving Commit knowledge.
    ClosedWithCommit(CommitKnowledge),
    /// A forced kernel teardown with its full receipt.
    Forced(Box<ForcedOutcome>),
    /// Refused for uncommitted changes; nothing was closed.
    Dirty(Box<DirtyReport>),
}

impl WorkspaceApi<'_> {
    /// Requests one explicit normal terminal unmount that discards any
    /// uncommitted changes. The daemon probes the
    /// kernel reversibly: Busy leaves the Workspace Ready and usable. Success is
    /// acknowledged only after detach, every loop join, daemon-work drain,
    /// kernel-owner revocation and logical Close. Retained custody is returned
    /// as its own typed cause; this facade adds no teardown shortcut.
    pub fn unmount(
        &mut self,
        token: WorkspaceToken,
        force: bool,
    ) -> Result<Unmounted, Box<OperationFailure>> {
        if force {
            return self.force_unmount(token, false);
        }
        self.unmount_checked(token, true)
    }
    /// One normal terminal unmount that refuses uncommitted changes, with
    /// their paths, unless `discard`.
    pub fn unmount_checked(
        &mut self,
        token: WorkspaceToken,
        discard: bool,
    ) -> Result<Unmounted, Box<OperationFailure>> {
        let request = Request::Unmount(UnmountControl { token, discard });
        match self.exchange(request.clone())? {
            Reply::Unmounted(_) => Ok(Unmounted::Closed),
            Reply::UnmountedWithCommit(_, commit) => Ok(Unmounted::ClosedWithCommit(commit)),
            Reply::Dirty(report) if !discard => Ok(Unmounted::Dirty(report)),
            reply => Err(OperationFailure::unexpected(request, reply)),
        }
    }
    /// Requests one explicit forced terminal unmount. `relinquish_unknown` is
    /// required for unknown custody unless the Workspace is broken. Any such
    /// outcome stays unknown. A refusal before any effect is a remote
    /// cause; retained custody, with its forced facts, is its own typed cause.
    /// This facade signals no process and never replays the request.
    pub fn force_unmount(
        &mut self,
        token: WorkspaceToken,
        relinquish_unknown: bool,
    ) -> Result<Unmounted, Box<OperationFailure>> {
        let request = Request::ForceUnmount {
            token,
            relinquish_unknown,
        };
        match self.exchange(request.clone())? {
            Reply::ForceUnmounted(closed) => Ok(Unmounted::Forced(Box::new(closed.outcome))),
            // An entry with no kernel connection is only closed logically
            // (#538): there are no abort/detach facts to report.
            Reply::Unmounted(closed) if closed == token => Ok(Unmounted::Closed),
            Reply::UnmountedWithCommit(closed, commit) if closed == token => {
                Ok(Unmounted::ClosedWithCommit(commit))
            }
            reply => Err(OperationFailure::unexpected(request, reply)),
        }
    }
}
