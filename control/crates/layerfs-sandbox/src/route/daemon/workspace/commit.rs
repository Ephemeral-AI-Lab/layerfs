//! Explicit Commit over the existing daemon constructor/publication owner.
use super::WorkspaceApi;
use crate::route::daemon::failure::exchange_traced;
use crate::OperationFailure;
use layerfs_history::CommitOutcome;
use layerfs_protocol::daemon::{
    CommitControl, ConflictReport, MergedCommit, Reply, Request, WorkspaceToken,
};
use layerfs_protocol::sdk::SdkValue;

/// The daemon's answer to one Workspace Commit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CommitReply {
    /// Published against the head the Workspace was bound to, or forced.
    Committed(Box<CommitOutcome>),
    /// Publication confirmed but the local base was not advanced.
    Folded(Box<CommitOutcome>),
    /// A folded publication with merge diagnostics.
    MergeFolded(Box<MergedCommit>),
    /// Merged with a moved head, then published.
    Merged(Box<MergedCommit>),
    /// Refused for conflicts; nothing was published.
    Conflict(Box<ConflictReport>),
}

impl WorkspaceApi<'_> {
    /// Requests one Commit and returns its original known publication/install result.
    /// The daemon captures the Workspace's shared published frontier and constructs
    /// it; this facade sends one request and infers nothing from the binding.
    /// A merged publication returns its outcome; a conflict is unexpected here.
    pub fn commit(
        &mut self,
        token: WorkspaceToken,
    ) -> Result<CommitOutcome, Box<OperationFailure>> {
        let request = Request::Commit(CommitControl {
            token,
            force: false,
            message: None,
            caller: None,
            expected: None,
        });
        match self.exchange(request.clone())? {
            Reply::Committed(outcome) | Reply::Folded(outcome) => Ok(outcome),
            Reply::MergeCommitted(merged) | Reply::MergeFolded(merged) => Ok(merged.outcome),
            reply => Err(OperationFailure::unexpected(request, reply)),
        }
    }

    /// Requests one Commit; `force` publishes over a moved head instead of
    /// merging, and `agent` and `call` are recorded on the Commit. Returns the publication, the merged publication or the
    /// conflict refusal.
    pub fn commit_with(
        &mut self,
        control: CommitControl,
    ) -> Result<CommitReply, Box<OperationFailure>> {
        self.commit_attempt(control, None, None)
            .map(|(reply, _)| reply)
    }

    /// Commit once on an active UNC export. The caller exclusively owns
    /// the client, has paused all writes and supplies the complete set.
    /// Preparation failure leaves the export attached. A lost reply cannot
    /// authorize another publication.
    #[cfg(windows)]
    pub fn commit_unc(
        &mut self,
        value: layerfs_protocol::daemon::WindowsCommit,
    ) -> Result<CommitReply, Box<OperationFailure>> {
        let request = Request::WindowsCommit(Box::new(value));
        let reply = self.exchange(request.clone())?;
        answered(request, reply)
    }

    /// [`Self::commit_with`] traced under the nonzero `scope`: the same one
    /// Commit, and the daemon's telemetry of it when it sent any. The daemon
    /// also writes the observation's records to its log.
    pub fn commit_traced(
        &mut self,
        control: CommitControl,
        scope: [u8; 32],
    ) -> Result<(CommitReply, Option<SdkValue>), Box<OperationFailure>> {
        self.commit_attempt(control, None, Some(scope))
    }

    /// Carry an optional caller identity unchanged through traced and plain calls.
    pub fn commit_attempt(
        &mut self,
        control: CommitControl,
        attempt: Option<layerfs_history::CommitAttempt>,
        scope: Option<[u8; 32]>,
    ) -> Result<(CommitReply, Option<SdkValue>), Box<OperationFailure>> {
        let request = match attempt {
            Some(id) => Request::CommitAttempt(control, id),
            None => Request::Commit(control),
        };
        let (reply, telemetry) = match scope {
            Some(scope) => exchange_traced(self.control, request.clone(), scope)?,
            None => (self.exchange(request.clone())?, None),
        };
        Ok((answered(request, reply)?, telemetry))
    }
}

fn answered(request: Request, reply: Reply) -> Result<CommitReply, Box<OperationFailure>> {
    match reply {
        Reply::Folded(outcome) => Ok(CommitReply::Folded(Box::new(outcome))),
        Reply::MergeFolded(merged) => Ok(CommitReply::MergeFolded(merged)),
        Reply::Committed(outcome) => Ok(CommitReply::Committed(Box::new(outcome))),
        Reply::MergeCommitted(merged) => Ok(CommitReply::Merged(merged)),
        Reply::Conflict(report) => Ok(CommitReply::Conflict(report)),
        reply => Err(OperationFailure::unexpected(request, reply)),
    }
}
