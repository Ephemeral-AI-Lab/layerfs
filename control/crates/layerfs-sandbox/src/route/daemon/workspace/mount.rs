//! Logical binding and kernel mount acknowledgements.
use crate::{internal::Control, OperationFailure};
use layerfs_history::{BranchId, BranchSnapshot, WorkspaceId};
use layerfs_protocol::daemon::{MountPlace, ReadyMount, Reply, Request, WorkspaceToken};
use std::fmt;

/// Explicit filesystem operations on one caller-owned sequential control channel.
/// Concurrent callers use separate authenticated channels. This owns no process.
pub struct WorkspaceApi<'a> {
    pub control: &'a mut Control,
    /// The Sandbox and machine a mount through this channel belongs to,
    /// when its caller knows them: the daemon registers the holder with
    /// them. Both absent when the caller knows neither.
    pub place: MountPlace,
    /// A mount through this channel asks for the kernel's writeback cache
    /// ([`Request::AttachWith`]); false keeps [`Request::Attach`].
    pub writeback: bool,
    /// A host mount through this channel uses FUSE-over-io_uring
    /// ([`Request::AttachWith`]); a Sandbox or NFS route refuses it.
    pub io_uring: bool,
    /// The existing empty folder a mount through this channel attaches at
    /// (a host mount's `--path`, [`Request::AttachWith`]'s `target`); none
    /// mounts in the daemon's mount home.
    pub target: Option<String>,
    /// A mount through this channel asks for `allow_other` (a host mount's
    /// `--allow-other`, #1207, [`Request::AttachWith`]); the daemon refuses
    /// it off the `fuse-user` route or without `user_allow_other`.
    pub allow_other: bool,
}
impl<'a> WorkspaceApi<'a> {
    /// Borrows this Sandbox's original authenticated filesystem control owner.
    #[cfg(unix)]
    pub fn new(sandbox: &'a mut crate::ProviderSandbox) -> Self {
        Self::from_control(&mut sandbox.control)
    }
    /// Borrows an authenticated control channel directly.
    #[cfg(unix)]
    pub fn from_control(control: &'a mut Control) -> Self {
        Self {
            control,
            place: MountPlace::default(),
            writeback: false,
            io_uring: false,
            target: None,
            allow_other: false,
        }
    }
    /// Gives a mount through this channel the place it belongs to (its
    /// Sandbox, machine and the generation its record named, when known); a
    /// mount then registers them beside its Workspace.
    #[must_use]
    pub fn placed(mut self, place: MountPlace) -> Self {
        self.place = place;
        self
    }
    /// Mounts through this channel attach at `target` when given
    /// ([`Self::target`]).
    #[must_use]
    pub fn at_target(mut self, target: Option<String>) -> Self {
        self.target = target;
        self
    }
    /// Mounts through this channel ask for the kernel's writeback cache
    /// when `writeback`.
    #[must_use]
    pub fn with_writeback(mut self, writeback: bool) -> Self {
        self.writeback = writeback;
        self
    }
    /// Mounts through this channel use FUSE-over-io_uring when `io_uring`.
    #[must_use]
    pub fn with_io_uring(mut self, io_uring: bool) -> Self {
        self.io_uring = io_uring;
        self
    }
    /// Mounts through this channel ask for `allow_other` when
    /// `allow_other` ([`Self::allow_other`]).
    #[must_use]
    pub fn with_allow_other(mut self, allow_other: bool) -> Self {
        self.allow_other = allow_other;
        self
    }
    pub fn exchange(&mut self, request: Request) -> Result<Reply, Box<crate::OperationFailure>> {
        crate::route::daemon::failure::exchange(self.control, request)
    }
}

/// Original logical binding. It carries no mounted location or kernel readiness.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BoundWorkspace {
    /// Exact acknowledged namespace/incarnation.
    pub token: WorkspaceToken,
    /// Coherent selected Branch/root snapshot, without a whole-tree scan.
    pub binding: BranchSnapshot,
}

/// A Workspace that is both bound and kernelly Ready.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MountedWorkspace {
    /// First acknowledgement: the Store/engine binding.
    pub bound: BoundWorkspace,
    /// Second acknowledgement: mount directory and negotiated kernel profile.
    pub ready: ReadyMount,
}
impl MountedWorkspace {
    /// Whether it was mounted with the kernel's writeback cache, as its
    /// Ready receipt's negotiated profile says ([`MountReceipt::writeback`]).
    ///
    /// [`MountReceipt::writeback`]: layerfs_protocol::daemon::MountReceipt::writeback
    pub fn writeback(&self) -> bool {
        self.ready.receipt.writeback()
    }
}

/// A mount stopped at its second acknowledgement. The binding is known and
/// stays bound; whether a kernel connection exists is exactly what `attach`
/// records. Nothing was rebound, re-attached or unmounted on the caller's behalf.
#[derive(Debug)]
pub struct MountFailure {
    /// Original acknowledged binding, when the first step completed.
    pub bound: Option<BoundWorkspace>,
    /// Original failure of the step that stopped: bind when `bound` is absent.
    pub failure: Box<OperationFailure>,
}
/// In plain words, never `Debug` text: the failed step's cause, and
/// whether the Workspace stayed bound.
impl fmt::Display for MountFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.failure)?;
        if self.bound.is_some() {
            f.write_str("; the Workspace stays bound, not attached")?;
        }
        Ok(())
    }
}
impl WorkspaceApi<'_> {
    /// Two separately acknowledged attempts: bind, then attach. Each keeps its
    /// own original failure; a failed attach leaves the Workspace bound.
    pub fn mount(
        &mut self,
        workspace: WorkspaceId,
        branch: BranchId,
    ) -> Result<MountedWorkspace, Box<MountFailure>> {
        let bound = self.bind(workspace, branch);
        self.attached(bound, None)
    }
    /// [`Self::mount`] of Branch `branch` of project `project`, which the
    /// daemon finds by name (#64): the caller reads no Store. A Workspace
    /// `name` is its mount point's folder (#846); none keeps the daemon's
    /// namespace number.
    pub fn mount_named(
        &mut self,
        workspace: WorkspaceId,
        (project, branch): (&str, &str),
        name: Option<&str>,
    ) -> Result<MountedWorkspace, Box<MountFailure>> {
        let bound = self.bind_named(workspace, project, branch);
        self.attached(bound, name)
    }
    /// The attach step of a mount whose bind answered `bound`.
    fn attached(
        &mut self,
        bound: Result<BoundWorkspace, Box<OperationFailure>>,
        name: Option<&str>,
    ) -> Result<MountedWorkspace, Box<MountFailure>> {
        let bound = bound.map_err(|failure| {
            Box::new(MountFailure {
                bound: None,
                failure,
            })
        })?;
        let ready = match name {
            Some(name) => self.attach_named(bound.token, name),
            None => self.attach(bound.token),
        };
        match ready {
            Ok(ready) => Ok(MountedWorkspace { bound, ready }),
            Err(failure) => Err(Box::new(MountFailure {
                bound: Some(bound),
                failure,
            })),
        }
    }
}
