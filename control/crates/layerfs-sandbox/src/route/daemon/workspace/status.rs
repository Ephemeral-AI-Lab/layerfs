//! Bounded original Workspace observations, never a hidden Store refresh.
use super::WorkspaceApi;
use crate::{OperationCause, OperationFailure};
use layerfs_protocol::daemon::{Reply, Request, WorkspaceStatus, WorkspaceToken};
use layerfs_protocol::sdk::SdkRefusal;

/// A Workspace's status as `workspace.status` reads it ([`WorkspaceApi::observe`]).
#[derive(Clone, Debug, PartialEq)]
pub struct Observed {
    /// The daemon's Status record.
    pub status: WorkspaceStatus,
    /// The daemon's refusal of the Drain before it, when it refused: the
    /// status is then read without the kernel's cached writes written out.
    pub drain: Option<SdkRefusal>,
}

impl WorkspaceApi<'_> {
    /// Observes existing maintained state once. No unknown outcome is settled.
    pub fn status(
        &mut self,
        token: WorkspaceToken,
    ) -> Result<WorkspaceStatus, Box<OperationFailure>> {
        let request = Request::Status(token);
        match self.exchange(request.clone())? {
            Reply::Status(status) => Ok(*status),
            reply => Err(OperationFailure::unexpected(request, reply)),
        }
    }

    /// Writes out, once, the pages the kernel holds dirty for a writeback
    /// Workspace's files open for writing, or what the NFS client holds of
    /// one served over NFS, so a following [`Self::status`]
    /// sees them; a no-op for any other Workspace. A
    /// refusal is the daemon's answer, kept as it came.
    pub fn drain(&mut self, token: WorkspaceToken) -> Result<(), Box<OperationFailure>> {
        let request = Request::Drain(token);
        match self.exchange(request.clone())? {
            Reply::Drained(drained) if drained == token => Ok(()),
            reply => Err(OperationFailure::unexpected(request, reply)),
        }
    }

    /// A status as `workspace.status` reads it: one [`Self::status`]; for a
    /// Workspace whose Ready receipt says the kernel can hold finished writes
    /// (its writeback cache, or the NFS route), a [`Self::drain`] and a second
    /// one, so its changes are what a Commit would take. A Drain the daemon
    /// refused does not fail the read: its refusal is [`Observed::drain`]. Any
    /// other Drain failure (a lost or unreadable answer) is the read's failure.
    pub fn observe(&mut self, token: WorkspaceToken) -> Result<Observed, Box<OperationFailure>> {
        let status = self.status(token)?;
        let ready = status.kernel.as_ref().and_then(|k| k.ready.as_ref());
        if !ready.is_some_and(|ready| ready.receipt.holds_writes()) {
            let drain = None;
            return Ok(Observed { status, drain });
        }
        let drain = match self.drain(token) {
            Ok(()) => None,
            Err(failure) => match &failure.cause {
                OperationCause::Remote(_) | OperationCause::Unexpected(Reply::SdkRefused(_)) => {
                    crate::route::daemon::refusal::refusal(&failure)
                }
                _ => return Err(failure),
            },
        };
        let status = self.status(token)?;
        Ok(Observed { status, drain })
    }
}
