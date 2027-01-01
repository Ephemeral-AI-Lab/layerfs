//! Logical binding and kernel mount acknowledgements.
use crate::{internal::Control, OperationFailure};
use layerfs_history::{BranchSnapshot, WorkspaceId};
use layerfs_protocol::daemon::{
    BindTarget, MountPlace, ReadyMount, Reply, Request, WorkspaceToken,
};

/// Explicit filesystem operations on one caller-owned sequential control channel.
/// Concurrent callers use separate authenticated channels. This owns no process.
pub struct WorkspaceApi<'a> {
    pub control: &'a mut Control,
    /// The Sandbox and machine a mount through this channel belongs to,
    /// when its caller knows them: the daemon registers the holder with
    /// them. Both absent when the caller knows neither.
    pub place: MountPlace,
    /// A mount through this channel asks for the kernel's writeback cache
    /// ([`Request::Mount`]'s `options`).
    pub writeback: bool,
    /// The existing empty folder a mount through this channel attaches at
    /// (a host mount's `--path`); none
    /// mounts in the daemon's mount home.
    pub target: Option<String>,
    /// A mount through this channel asks for `allow_other` (a host mount's
    /// `--allow-other`, #1207); the daemon refuses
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
    pub fn from_control(control: &'a mut Control) -> Self {
        Self {
            control,
            place: MountPlace::default(),
            writeback: false,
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

impl WorkspaceApi<'_> {
    /// One Mount request, which binds and attaches: a new Workspace of Branch
    /// `branch` of project `project`, which the daemon finds by name (#64):
    /// the caller reads no Store. `name` is its mount point's folder (#846);
    /// none keeps the daemon's namespace number. An attach the daemon
    /// definitely refuses is unbound there before it answers.
    pub fn mount_named(
        &mut self,
        workspace: WorkspaceId,
        (project, branch): (&str, &str),
        name: Option<&str>,
    ) -> Result<MountedWorkspace, Box<OperationFailure>> {
        let request = Request::Mount {
            workspace,
            target: BindTarget::Named {
                project: project.to_owned(),
                branch: branch.to_owned(),
            },
            place: self.place.clone(),
            options: layerfs_protocol::daemon::MountOptions {
                writeback: self.writeback,
                name: name.map(str::to_owned),
                target: self.target.clone(),
                allow_other: self.allow_other,
            },
        };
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
}
