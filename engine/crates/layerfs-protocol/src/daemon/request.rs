//! One correlated bounded control request, never an immutable-content upload.
use crate::{
    daemon::history::*,
    provision::install::ControlError,
    wire::{Reader, Writer},
};
use layerfs_history::{BranchId, WorkspaceId};
pub(crate) const MAGIC: &[u8] = b"LFSC\x04";
/// A named mount's project and Branch names travel as given, invalid ones
/// too (the daemon refuses them as its lookup does), up to the field limit.
const NAME_FIELD: usize = u16::MAX as usize;
/// The longest Workspace name a named attach carries (S §2.3).
pub const MOUNT_NAME_LIMIT: usize = 63;

/// `name` as one folder of a daemon's mount home (#846): a Workspace name's
/// rule (S §2.3), 1 to 63 lowercase letters, digits, `_`, `.` and `-`,
/// starting and ending with a letter or digit. So it is one plain path
/// segment, never `.`, `..` or a hidden folder such as the NFS companions'
/// `.appledouble`.
pub fn checked_mount_name(name: &str) -> Result<&str, ControlError> {
    let bytes = name.as_bytes();
    let edge = |b: &u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let plain = (1..=MOUNT_NAME_LIMIT).contains(&bytes.len())
        && bytes
            .iter()
            .all(|b| edge(b) || matches!(b, b'_' | b'.' | b'-'))
        && bytes.first().is_some_and(edge)
        && bytes.last().is_some_and(edge);
    if plain {
        Ok(name)
    } else {
        Err(ControlError("mount name"))
    }
}
/// `target` as an explicit mount point: absolute, at most
/// [`MOUNT_DIRECTORY_LIMIT`](crate::daemon::MOUNT_DIRECTORY_LIMIT) bytes, no
/// NUL, no `.` or `..` component and not the root directory.
pub fn checked_mount_target(target: &str) -> Result<&str, ControlError> {
    let path = std::path::Path::new(target);
    let plain = path.is_absolute()
        && path.parent().is_some()
        && target.len() <= crate::daemon::MOUNT_DIRECTORY_LIMIT
        && !target.as_bytes().contains(&0)
        && !target.split('/').any(|part| part == "." || part == "..");
    if plain {
        Ok(target)
    } else {
        Err(ControlError("mount target"))
    }
}
impl Call {
    /// Encodes one checked request. Failure before send has no remote effect.
    pub fn encode(&self) -> Result<Vec<u8>, ControlError> {
        if self.id == 0 {
            return Err(ControlError("control correlation"));
        }
        let request = self.request.without_observation()?;
        let mut out = Writer::new(MAGIC);
        out.put(&self.id.to_be_bytes())?;
        if let Request::Observed { scope, traced, .. } = &self.request {
            out.byte(if *traced { 21 } else { 12 })?;
            out.put(scope)?;
        }
        match request {
            Request::Observed { .. } => return Err(ControlError("invalid observed operation")),
            Request::EndSession => out.byte(8)?,
            Request::Hello(value) => {
                out.byte(7)?;
                crate::daemon::hello::put_request(&mut out, value)?;
            }
            Request::Mount {
                workspace,
                target,
                place,
                options,
            } => {
                out.byte(33)?;
                out.put(&workspace.to_bytes())?;
                match target {
                    BindTarget::Id(branch) => {
                        out.byte(1)?;
                        out.put(&branch.to_bytes())?;
                    }
                    BindTarget::Named { project, branch } => {
                        out.byte(2)?;
                        out.blob(project.as_bytes())?;
                        out.blob(branch.as_bytes())?;
                    }
                }
                put_place(&mut out, place)?;
                out.byte(
                    u8::from(options.writeback)
                        | (u8::from(options.name.is_some()) << 1)
                        | (u8::from(options.target.is_some()) << 2)
                        | (u8::from(options.allow_other) << 3),
                )?;
                if let Some(name) = &options.name {
                    out.blob(checked_mount_name(name)?.as_bytes())?;
                }
                if let Some(target) = &options.target {
                    out.blob(checked_mount_target(target)?.as_bytes())?;
                }
            }
            Request::Sdk(value) => {
                out.byte(20)?;
                crate::sdk::put_call(&mut out, value)?;
            }
            Request::Commit(value, attempt) => {
                out.byte(2)?;
                out.optional(attempt.as_ref(), |out, id| out.put(id.as_slice()))?;
                crate::daemon::commit::put_commit_control(&mut out, value)?;
            }
            Request::Status(token) => {
                out.byte(3)?;
                put_token(&mut out, *token)?;
            }
            Request::Drain(token) => {
                out.byte(19)?;
                put_token(&mut out, *token)?;
            }
            Request::DetachRevoked(token, ticket) => {
                out.byte(29)?;
                put_token(&mut out, *token)?;
                out.put(&ticket.to_be_bytes())?;
            }
            Request::ResumeRelease(token) => {
                out.byte(32)?;
                put_token(&mut out, *token)?;
            }
            Request::RevokeForUnmount(token) => {
                out.byte(30)?;
                put_token(&mut out, *token)?;
            }
        }
        Ok(out.0)
    }
    /// Decodes exactly one original request. Unknown tags/versions are refused.
    pub fn decode(bytes: &[u8]) -> Result<Self, ControlError> {
        let mut input = Reader::new(bytes, MAGIC)?;
        let id = u64::from_be_bytes(input.array()?);
        if id == 0 {
            return Err(ControlError("control correlation"));
        }
        let tag = input.byte()?;
        let traced = tag == 21;
        let observed = tag == 12 || traced;
        let scope = if observed {
            let scope = input.array::<32>()?;
            if scope == [0; 32] {
                return Err(ControlError("zero observation scope"));
            }
            Some(scope)
        } else {
            None
        };
        let tag = if observed {
            let inner = input.byte()?;
            if matches!(inner, 7 | 8 | 12 | 21) {
                return Err(ControlError("invalid observed operation"));
            }
            inner
        } else {
            tag
        };
        // Retired: 1 (bind-only Mount), 5, 6, 9 (Attach), 10 (Locate),
        // 13 (Cleanup), 14 (#1696), 15–18 and 22–26 (older Mount/Attach/Commit
        // forms), and 31 (ReleaseUnattached). Combined Mount is tag 33.
        let request = match tag {
            8 => Request::EndSession,
            7 => Request::Hello(crate::daemon::hello::request(&mut input)?),
            33 => {
                let workspace = history(WorkspaceId::from_authority(input.array()?))?;
                let target = match input.byte()? {
                    1 => BindTarget::Id(history(BranchId::from_bytes(input.array()?))?),
                    2 => BindTarget::Named {
                        project: input.text(NAME_FIELD)?,
                        branch: input.text(NAME_FIELD)?,
                    },
                    _ => return Err(ControlError("mount target kind")),
                };
                let place = place(&mut input)?;
                let flags = input.byte()?;
                if flags & !0b1111 != 0 {
                    return Err(ControlError("mount flags"));
                }
                let name = match flags & 2 != 0 {
                    true => Some(checked_mount_name(&input.text(MOUNT_NAME_LIMIT)?)?.to_owned()),
                    false => None,
                };
                let mount_target = match flags & 4 != 0 {
                    true => Some(
                        checked_mount_target(&input.text(crate::daemon::MOUNT_DIRECTORY_LIMIT)?)?
                            .to_owned(),
                    ),
                    false => None,
                };
                Request::Mount {
                    workspace,
                    target,
                    place,
                    options: crate::daemon::MountOptions {
                        writeback: flags & 1 != 0,
                        name,
                        target: mount_target,
                        allow_other: flags & 8 != 0,
                    },
                }
            }
            2 => {
                let attempt = input.optional(|input| {
                    Ok(layerfs_history::CommitAttempt::from_bytes(input.array()?))
                })?;
                Request::Commit(crate::daemon::commit::commit_control(&mut input)?, attempt)
            }
            20 => Request::Sdk(crate::sdk::call(&mut input)?),
            3 => Request::Status(token(&mut input)?),
            19 => Request::Drain(token(&mut input)?),
            29 => Request::DetachRevoked(token(&mut input)?, u64::from_be_bytes(input.array()?)),
            32 => Request::ResumeRelease(token(&mut input)?),
            30 => Request::RevokeForUnmount(token(&mut input)?),
            _ => return Err(ControlError("control operation")),
        };
        input.finish()?;
        let request = match scope {
            Some(scope) => Request::Observed {
                scope,
                request: Box::new(request),
                traced,
            },
            None => request,
        };
        Ok(Self { id, request })
    }
}
/// Writes the known names and place values of one placed mount.
fn put_place(out: &mut Writer, place: &MountPlace) -> Result<(), ControlError> {
    let flags = u8::from(place.sandbox.is_some())
        | (u8::from(place.machine.is_some()) << 1)
        | (u8::from(place.generation.is_some()) << 2)
        | (u8::from(place.machine_incarnation.is_some()) << 3);
    out.byte(flags)?;
    for name in [
        &place.sandbox,
        &place.machine,
        &place.generation,
        &place.machine_incarnation,
    ]
    .into_iter()
    .flatten()
    {
        out.blob(name.as_bytes())?;
    }
    Ok(())
}

/// Reads the known names and place values of one placed mount.
fn place(input: &mut Reader<'_>) -> Result<MountPlace, ControlError> {
    let flags = input.byte()?;
    if flags & !0b1111 != 0 {
        return Err(ControlError("mount place"));
    }
    let mut name = |bit: u8| {
        (flags & bit != 0)
            .then(|| input.text(NAME_FIELD))
            .transpose()
    };
    Ok(MountPlace {
        sandbox: name(1)?,
        machine: name(2)?,
        generation: name(4)?,
        machine_incarnation: name(8)?,
    })
}

// Public mount-control vocabulary; no immutable-content data service.
use layerfs_history::{error::MovedState, BranchSnapshot, CommitOutcome};
/// Exact daemon-local namespace plus authority incarnation. Never redirect a stale token.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WorkspaceToken {
    /// Authority-selected Workspace incarnation.
    pub workspace: WorkspaceId,
    /// Original local namespace returned by the owner; never reused by this daemon.
    pub namespace: i64,
}
/// The Sandbox and machine a mount belongs to, when the caller knows them.
/// The holder report of a live mount shows them beside its Workspace; a
/// caller that knows neither leaves both absent and the report keeps the
/// Workspace alone.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MountPlace {
    /// The Sandbox the mounting daemon serves, when known.
    pub sandbox: Option<String>,
    /// The machine that Sandbox runs on, when known.
    pub machine: Option<String>,
    /// The generation the Sandbox record named when the caller read it, when
    /// known. A mount intent records it, so a later tombstone retiring that
    /// generation proves the mount dead without an operator.
    pub generation: Option<String>,
    /// The machine record's current ordered incarnation when the caller read
    /// it, when known. A mount intent records it, so a later machine
    /// incarnation proves the mount dead even though the daemon process is
    /// not the worker that recorded the value.
    pub machine_incarnation: Option<String>,
}

impl MountPlace {
    /// The place a caller names, by the names it knows (`None` when not).
    /// An empty name is no name: only a real one is reported.
    #[must_use]
    pub fn new(sandbox: Option<&str>, machine: Option<&str>) -> Self {
        let known = |name: Option<&str>| name.filter(|name| !name.is_empty()).map(str::to_owned);
        Self {
            sandbox: known(sandbox),
            machine: known(machine),
            generation: None,
            machine_incarnation: None,
        }
    }

    /// The same place with the Sandbox `generation` its record named, when the
    /// caller read one. An empty generation is no generation.
    #[must_use]
    pub fn with_generation(self, generation: Option<&str>) -> Self {
        Self {
            generation: generation
                .filter(|generation| !generation.is_empty())
                .map(str::to_owned),
            ..self
        }
    }

    /// The same place with the machine record's current `incarnation`, when
    /// the caller read one. An empty incarnation is no incarnation.
    #[must_use]
    pub fn with_machine_incarnation(self, incarnation: Option<&str>) -> Self {
        Self {
            machine_incarnation: incarnation
                .filter(|incarnation| !incarnation.is_empty())
                .map(str::to_owned),
            ..self
        }
    }

    /// True when either name is known: a mount then reports what it knows.
    #[must_use]
    pub fn known(&self) -> bool {
        self.sandbox.is_some() || self.machine.is_some()
    }
}

/// One explicitly requested control operation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Request {
    /// Execute one ordinary control once and report its existing numeric work
    /// to the daemon's diagnostic sink. No observation preference is retained.
    /// Nested observations, Hello and EndSession are invalid.
    Observed {
        /// Fresh caller-selected public diagnostic scope for this channel/run.
        /// Zero is invalid. The daemon keeps no registry of previously used scopes.
        scope: [u8; 32],
        /// One original ordinary operation, never another observation wrapper.
        request: Box<Request>,
        /// The SDK trace route: the daemon also records phase timing and
        /// answers [`Reply::Observed`] with that telemetry, and a failed
        /// diagnostic write is reported there instead of ending the
        /// connection. False keeps the original records-only observation.
        traced: bool,
    },
    /// End this authenticated control session; no Workspace is closed.
    EndSession,
    /// Observe/wait for actual daemon startup, separate from a mount mount.
    Hello(crate::daemon::hello::HelloRequest),
    /// Bind the Branch and attach its kernel mount in one request.
    /// If attach fails cleanly, the daemon undoes the binding itself before
    /// answering so no unattached Workspace is visible from outside.
    Mount {
        /// New authority incarnation.
        workspace: WorkspaceId,
        /// The Branch to bind, by id or by project and Branch name.
        target: BindTarget,
        /// The Sandbox and machine the mount belongs to, as known; the
        /// default place knows neither.
        place: MountPlace,
        /// Writeback, mount name, explicit target path, and allow_other options.
        options: crate::daemon::MountOptions,
    },
    /// One SDK call answered by a value or a typed SDK refusal.
    Sdk(crate::sdk::SdkCall),
    /// Capture the published frontier, construct it in the daemon, merge it
    /// with a moved head unless forced, Save and publish; under the caller's
    /// own Commit identity when it holds one.
    Commit(
        crate::daemon::commit::CommitControl,
        Option<layerfs_history::CommitAttempt>,
    ),
    /// Observe maintained local state without reading or refreshing the Store.
    Status(WorkspaceToken),
    /// Write out every page a writeback Workspace's kernel holds dirty for a
    /// file open for writing, answered when they reached the overlay. A
    /// no-op for a Workspace mounted without writeback.
    Drain(WorkspaceToken),
    /// Explicitly resume a refused Store release after terminal detach.
    ResumeRelease(WorkspaceToken),
    /// Permanently fence this instance before stopping its commands.
    RevokeForUnmount(WorkspaceToken),
    /// Consume this generation's most recently acknowledged detach ticket.
    DetachRevoked(WorkspaceToken, u64),
}
/// The Branch a [`Request::Mount`] binds.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BindTarget {
    /// The selected Branch.
    Id(BranchId),
    /// The Branch a project and Branch name select (#64): the daemon finds
    /// it on the new Workspace's own Store reader, so the caller reads no
    /// Store. A missing project or Branch is answered
    /// [`crate::control::Reply::SdkRefused`] `NoSuchProject` or
    /// `NoSuchBranch`, as the Store service's lookup refuses it.
    Named {
        /// The project's name, as the caller gave it.
        project: String,
        /// The Branch's name in that project, as the caller gave it.
        branch: String,
    },
}
impl Request {
    /// Returns the original operation after validating at most one observation
    /// layer. This validation never allocates, traverses or executes a request.
    pub fn without_observation(&self) -> Result<&Self, crate::provision::install::ControlError> {
        match self {
            Self::Observed { scope, request, .. } => {
                if *scope == [0; 32] {
                    return Err(crate::provision::install::ControlError(
                        "zero observation scope",
                    ));
                }
                match request.as_ref() {
                    Self::Observed { .. } | Self::Hello(_) | Self::EndSession => Err(
                        crate::provision::install::ControlError("invalid observed operation"),
                    ),
                    operation => Ok(operation),
                }
            }
            operation => Ok(operation),
        }
    }
}
/// Correlation for one attempted request on an authenticated connection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Call {
    /// Nonzero original correlation.
    pub id: u64,
    /// Exact original command.
    pub request: Request,
}
/// Last acknowledged control-owner disposition, copied with its installed binding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Activity {
    /// No admitted control Commit or terminal transition.
    Idle,
    /// One admitted Commit is running; this does not predict its result.
    Committing,
    /// Terminal close is admitted; no new Commit may enter.
    Closing,
    /// An original unknown must retain custody; normal Commit/unmount are refused.
    Uncertain,
    /// Publication is known but local installation did not complete normally.
    LocalFailure,
    /// One mount Attach is admitted; its outcome is not yet known.
    Attaching,
}
/// One indexed engine state-row observation, with its own revision scope.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalObservation {
    /// Engine-installed immutable root at this row observation.
    pub base_root: [u8; 32],
    /// Maintained count of changed inodes that no Commit has installed, those
    /// a running or refused Commit holds included, without scanning. One that
    /// changed again meanwhile can count twice.
    pub dirty_inodes: u64,
    /// The same count of changed names.
    pub dirty_directory_entries: u64,
}
/// Scoped bounded observations; registry metadata and engine row have distinct epochs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkspaceStatus {
    /// Exact selected incarnation/namespace.
    pub token: WorkspaceToken,
    /// Last binding acknowledged by the control owner, never a Branch refresh.
    pub binding: BranchSnapshot,
    /// Disposition copied coherently with that binding.
    pub activity: Activity,
    /// Known publication retained after a local failure, when available.
    pub published: Option<CommitOutcome>,
    /// Separately scoped indexed engine observation taken after the control
    /// copy; absent when the engine refused the observation.
    pub local: Option<LocalObservation>,
    /// Why the Workspace is broken, when it is: its uncommitted changes are
    /// lost, and only a discarding or forced unmount ends it.
    pub broken: Option<String>,
    /// Kernel attachment block; absent from a daemon without kernel serving.
    pub kernel: Option<crate::daemon::mount::MountStatus>,
}
/// Typed refusal knowledge; the daemon retains its original detailed cause.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ControlCode {
    /// Original write/admission contention; earlier acknowledged Save waves may remain.
    Busy,
    /// Exact conditional Branch conflict, carried in moved.
    HeadMoved,
    /// Selected route or history record is absent.
    Missing,
    /// Declared control or owner capacity refused admission.
    Capacity,
    /// Invalid command or stale namespace token.
    Invalid,
    /// Definite failure; retained context is described by the original phase.
    Failed,
    /// An original outcome is uncertain and cannot be replayed or guessed.
    Unknown,
}
/// Original refused control operation, independent of message text parsing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ControlRefusal {
    /// Deciding typed category.
    pub code: ControlCode,
    /// Original operation phase, bounded control metadata.
    pub phase: String,
    /// Exact expected/actual Branch state for HeadMoved.
    pub moved: Option<MovedState>,
    /// Original known publication, including when local install failed.
    pub published: Option<CommitOutcome>,
    /// Original bounded cause description; never parsed to infer the category.
    pub detail: String,
}
/// Original command result. Bound is engine/Store preparation; Ready is kernel readiness.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Reply {
    /// Original control-session end acknowledgment; filesystem ownership is unchanged.
    SessionEnded,
    /// Original application startup observation; never mount Workspace Ready.
    Hello(crate::daemon::hello::DaemonStatus),
    /// Bound and kernel-attached Workspace from one [`Request::Mount`].
    /// `ready` is always `Some` when the daemon serves FUSE or NFS; headless
    /// test services assembled without kernel serving leave it `None`.
    Mounted {
        /// Original namespace token.
        token: WorkspaceToken,
        /// Exact selected binding.
        binding: BranchSnapshot,
        /// Kernel mount receipt and directory when kernel serving is assembled.
        ready: Option<Box<crate::daemon::mount::ReadyMount>>,
    },
    /// Original known history outcome after paired local installation.
    Committed {
        /// The publication.
        outcome: CommitOutcome,
        /// The merge with a moved head this Commit made, when it made one.
        merged: Option<Box<crate::daemon::commit::MergedCommit>>,
        /// Published, with local edits folded over the old base.
        folded: bool,
    },
    /// The value an SDK call returned.
    Sdk(crate::sdk::SdkValue),
    /// A refused SDK call.
    SdkRefused(crate::sdk::SdkRefusal),
    /// A Commit refused for conflicts: nothing was published.
    Conflict(Box<crate::daemon::commit::ConflictReport>),
    /// Bounded local observation with explicit owner scopes.
    Status(Box<WorkspaceStatus>),
    /// Logical terminal close acknowledged, with its Commit knowledge
    /// (`Absent` when none was retained); physical cleanup remains owner-driven.
    Unmounted(WorkspaceToken, crate::daemon::CommitKnowledge),
    /// Logical detach succeeded. A worker still owns cleanup.
    UnmountPending(WorkspaceToken, crate::daemon::CommitKnowledge),
    /// Admission is closed for this token. No detach is implied.
    Revoked(WorkspaceToken, u64),
    /// [`Request::Drain`] finished: every page the kernel held dirty for a
    /// file open for writing reached the Workspace's overlay.
    Drained(WorkspaceToken),
    /// Original typed refusal.
    Refused(ControlRefusal),
    /// Forced terminal close acknowledged with its dispositions and cleanup state.
    ForceUnmounted(Box<crate::daemon::forced::ForceUnmounted>),
    /// The answer to a traced observation: the operation's own reply,
    /// unchanged, and diagnostic telemetry beside it. Never nested.
    Observed {
        /// The original operation's reply.
        reply: Box<Reply>,
        /// Phase timing and diagnostics; never part of the operation result.
        telemetry: crate::sdk::SdkValue,
    },
}
/// Correlated original reply; transport failure does not reverse its effects.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Answer {
    /// Exact original request correlation.
    pub id: u64,
    /// Original result.
    pub reply: Reply,
}
