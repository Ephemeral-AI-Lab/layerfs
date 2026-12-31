//! Bounded original Workspace observations, never a hidden Store refresh.
use super::{MountedWorkspace, WorkspaceApi};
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

    /// A status as `workspace.status` reads it: for a Workspace whose Ready
    /// receipt says the kernel can hold finished writes (its writeback cache,
    /// or the NFS route), one [`Self::drain`] first,
    /// so its changes are what a Commit would take; then one
    /// [`Self::status`]. A Drain the daemon refused does not fail the read:
    /// its refusal is [`Observed::drain`]. Any other Drain failure (a lost
    /// or unreadable answer) is the read's failure, and no Status is sent.
    pub fn observe(&mut self, mount: &MountedWorkspace) -> Result<Observed, Box<OperationFailure>> {
        self.observe_token(mount.bound.token, Some(mount.ready.receipt.holds_writes()))
    }

    /// [`Self::observe`] by token alone (without a cached `MountedWorkspace`).
    /// When `holds_writes` is known `Some(false)`, sends only one Status RPC.
    /// When `Some(true)`, drains first then reads Status. When `None` (an older
    /// record without `writeback`), reads Status once and drains only if the
    /// receipt reports `holds_writes()`.
    pub fn observe_token(
        &mut self,
        token: WorkspaceToken,
        holds_writes: Option<bool>,
    ) -> Result<Observed, Box<OperationFailure>> {
        let try_drain = |api: &mut Self| -> Result<Option<SdkRefusal>, Box<OperationFailure>> {
            match api.drain(token) {
                Ok(()) => Ok(None),
                Err(failure) => match &failure.cause {
                    OperationCause::Remote(_)
                    | OperationCause::Unexpected(Reply::SdkRefused(_)) => {
                        Ok(crate::route::daemon::refusal::refusal(&failure))
                    }
                    _ => Err(failure),
                },
            }
        };
        match holds_writes {
            Some(true) => {
                let drain = try_drain(self)?;
                let status = self.status(token)?;
                Ok(Observed { status, drain })
            }
            Some(false) | None => {
                let status = self.status(token)?;
                let needs_drain = status
                    .kernel
                    .as_ref()
                    .and_then(|k| k.ready.as_ref())
                    .is_some_and(|r| r.receipt.holds_writes());
                if !needs_drain {
                    return Ok(Observed {
                        status,
                        drain: None,
                    });
                }
                let drain = try_drain(self)?;
                let status = self.status(token)?;
                Ok(Observed { status, drain })
            }
        }
    }
}
