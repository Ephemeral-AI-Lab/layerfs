//! Explicit Commit over the existing daemon constructor/publication owner.
use super::WorkspaceApi;
use crate::OperationFailure;
use layerfs_history::CommitOutcome;
use layerfs_protocol::daemon::{
    CommitControl, ConflictReport, MergedCommit, Reply, Request, WorkspaceToken,
};
use layerfs_protocol::sdk::SdkValue;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// The daemon's answer to one Workspace Commit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CommitReply {
    /// Published against the head the Workspace was bound to, or forced.
    Committed(Box<CommitOutcome>),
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
            Reply::Committed(outcome) => Ok(outcome),
            Reply::MergeCommitted(merged) => Ok(merged.outcome),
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
        let request = Request::Commit(control);
        commit_reply(self.exchange(request.clone())?)
            .map_err(|reply| OperationFailure::unexpected(request, reply))
    }

    /// Requests one Commit as a traced observation (`workspace commit
    /// --detail`): the daemon answers the same publication, merged
    /// publication or conflict refusal beside the observation's telemetry,
    /// the Commit's per-stage timers included when it keeps them. The
    /// telemetry is `None` when the daemon answered plain, as it does when
    /// the telemetry fits no reply frame.
    pub fn commit_observed(
        &mut self,
        control: CommitControl,
    ) -> Result<(CommitReply, Option<SdkValue>), Box<OperationFailure>> {
        let request = Request::Observed {
            scope: observation_scope(),
            request: Box::new(Request::Commit(control)),
            traced: true,
        };
        let (reply, telemetry) = match self.exchange(request.clone())? {
            Reply::Observed { reply, telemetry } => (*reply, Some(telemetry)),
            reply => (reply, None),
        };
        commit_reply(reply)
            .map(|reply| (reply, telemetry))
            .map_err(|reply| OperationFailure::unexpected(request, reply))
    }
}

/// A Commit's publication, merged publication or conflict refusal; any other
/// reply is the caller's unexpected one.
fn commit_reply(reply: Reply) -> Result<CommitReply, Reply> {
    match reply {
        Reply::Committed(outcome) => Ok(CommitReply::Committed(Box::new(outcome))),
        Reply::MergeCommitted(merged) => Ok(CommitReply::Merged(merged)),
        Reply::Conflict(report) => Ok(CommitReply::Conflict(report)),
        reply => Err(reply),
    }
}

/// A fresh public diagnostic scope for one observation: never zero, and
/// distinct across the calls of a process and across processes.
fn observation_scope() -> [u8; 32] {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let mut scope = [0; 32];
    scope[0] = 1;
    scope[1..5].copy_from_slice(&std::process::id().to_be_bytes());
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    scope[5..21].copy_from_slice(&nanos.to_be_bytes());
    let next = NEXT.fetch_add(1, Ordering::Relaxed);
    scope[21..29].copy_from_slice(&next.to_be_bytes());
    scope
}
