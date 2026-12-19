//! Per-mount kernel serving configuration, and the exact owners an entry keeps.
use super::super::kernel::{bounded, KernelConfig};
use layerfs_fuse::{
    session::{DrainStage, KernelSession, SessionFacts, SessionObserver, Undrained},
    DispatchError, MountRequests,
};
use layerfs_overlay::KernelMount;
use layerfs_protocol::daemon::{
    AbortDisposition, DetachDisposition, ForcedFacts, MountPhase, MountReceipt, MountWork,
    ReadyMount, TeardownCustody, TeardownStage, WorkspaceToken,
};
use std::fmt;

/// Kernel serving for every mount of this daemon; each mount has its own receive loops.
pub struct KernelServing {
    /// What every mount of this daemon attaches with.
    pub(super) config: KernelConfig,
}
impl KernelServing {
    /// Assembles the serving configuration; no thread starts here. A mount
    /// starts its own receive loops when it attaches. No mount, device or
    /// kernel effect.
    pub fn start(config: KernelConfig) -> Result<Self, std::io::Error> {
        Ok(Self { config })
    }
    pub(super) fn register(&self, mount: KernelMount) -> Result<MountRequests, DispatchError> {
        Ok(MountRequests::new(mount))
    }
    pub fn config(&self) -> &KernelConfig {
        &self.config
    }
}
impl fmt::Debug for KernelServing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KernelServing")
            .field("config", &self.config)
            .finish()
    }
}
pub(crate) struct Attached {
    pub session: KernelSession,
    pub ready: ReadyMount,
}
pub(crate) struct Leaving {
    pub ready: ReadyMount,
    pub observer: SessionObserver,
    pub phase: MountPhase,
}
/// Custody that a terminal or attach operation could not finish disposing.
/// Nothing here is dropped, retried or settled by a later observation.
pub(crate) struct Kept {
    pub ready: Option<ReadyMount>,
    pub stage: TeardownStage,
    pub detail: String,
    pub observer: Option<SessionObserver>,
    /// The original owner, exactly as the stopping boundary left it.
    pub evidence: Evidence,
    /// Abort effects as recorded where teardown stopped, including a normal
    /// unmount's stalled connection. Absent when no abort was attempted.
    pub forced: Option<ForcedFacts>,
}
impl fmt::Debug for Kept {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Kept")
            .field("ready", &self.ready)
            .field("stage", &self.stage)
            .field("detail", &self.detail)
            .field("observer", &self.observer)
            .field("evidence", &self.evidence)
            .field("forced", &self.forced)
            .finish()
    }
}
/// What a retained entry owns. `Stalled` can still be ended by one forced
/// unmount, and a `Forced` connection whose one detach the kernel refused
/// can be asked for that detach again; every other owner is kept as it is.
pub(crate) enum Evidence {
    /// A normal unmount's drain that stopped at `Join` after its plain detach.
    Stalled(Box<Undrained>),
    /// A normal unmount's connection whose teardown unwound before `detach`
    /// was attempted; neither detached nor aborted yet.
    Interrupted(Box<KernelSession>),
    /// A forced teardown's connection, wherever its drain stopped (#538).
    Forced(Box<Undrained>),
    /// An undrained session, a drained receipt or a refused engine completion.
    Other(Box<dyn fmt::Debug + Send>),
}
/// Shows the owner itself, as the retained-owner observation always has.
impl fmt::Debug for Evidence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stalled(undrained) | Self::Forced(undrained) => undrained.fmt(f),
            Self::Interrupted(session) => session.fmt(f),
            Self::Other(owner) => owner.fmt(f),
        }
    }
}
impl Kept {
    /// Whether one forced teardown may still finish this custody: either a
    /// stalled normal unmount whose abort control is bound and unused, or a
    /// pre-detach normal unmount whose teardown panicked before `detach`.
    pub(crate) fn forceable(&self) -> bool {
        let facts = self.observer.as_ref().map(SessionObserver::facts);
        if self.forced.is_some() || self.ready.is_none() {
            return false;
        }
        match &self.evidence {
            Evidence::Stalled(_) => facts.is_some_and(|facts| {
                facts.detached && facts.abort_bound && facts.aborted.is_none()
            }),
            Evidence::Interrupted(session) => {
                session.abort_bound()
                    && facts.is_some_and(|facts| !facts.detached && facts.aborted.is_none())
            }
            _ => false,
        }
    }
    /// Pre-detach panicked normal unmount that preserved its live session and
    /// retains its prior Commit custody rather than forcing from `Idle`.
    pub(crate) fn interrupted(&self) -> bool {
        matches!(self.evidence, Evidence::Interrupted(_)) && self.forceable()
    }
    /// A forced teardown stopped at its one plain detach, which the kernel
    /// refused `EBUSY`: its abort is written and the mount still held. A
    /// later unmount or force may ask for that detach again (#538).
    pub(crate) fn retryable(&self) -> bool {
        matches!(self.evidence, Evidence::Forced(_))
            && self.stage == TeardownStage::Detach
            && self.ready.is_some()
            && self.observer.is_some()
            && self.forced.as_ref().is_some_and(|facts| {
                facts.abort == AbortDisposition::Written && facts.detach == DetachDisposition::Busy
            })
    }
    pub(crate) fn custody(&self, token: WorkspaceToken) -> TeardownCustody {
        let facts = self.observer.as_ref().map(SessionObserver::facts);
        TeardownCustody {
            token,
            stage: self.stage,
            detached: facts.as_ref().is_some_and(|facts| facts.detached),
            work: facts.as_ref().map(work),
            detail: bounded(&self.detail),
            forced: self.forced.clone(),
            // What `teardown::forced::guard` and `take_retryable` admit.
            force_admitted: self.forceable() || self.retryable(),
        }
    }
}
pub(crate) fn stage(stage: DrainStage) -> TeardownStage {
    match stage {
        DrainStage::Detach => TeardownStage::Detach,
        DrainStage::Join => TeardownStage::Join,
        DrainStage::Owner => TeardownStage::Owner,
        DrainStage::Requests => TeardownStage::Requests,
        DrainStage::Lane => TeardownStage::Lane,
    }
}
fn narrow(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}
pub(crate) fn work(facts: &SessionFacts) -> MountWork {
    let lane = facts.work.unwrap_or_default();
    let count = |value: usize| u16::try_from(value).unwrap_or(u16::MAX);
    let (configured, entered, exited, joined) = facts.loops.map_or((0, 0, 0, 0), |loops| {
        (loops.configured, loops.entered, loops.exited, loops.joined)
    });
    MountWork {
        loops_configured: count(configured),
        loops_entered: count(entered),
        loops_exited: count(exited),
        loops_joined: count(joined),
        active: narrow(lane.active),
        retained: narrow(lane.retained),
        completed: lane.completed,
        served: facts.opcodes.served,
        inline: facts.opcodes.inline,
        refused: facts.opcodes.refused,
        terminal: facts.opcodes.terminal,
        forget_units: facts.opcodes.forget_units,
    }
}
/// Built only from a serving session: negotiation and mount entry are present.
pub(super) fn ready(
    token: WorkspaceToken,
    directory: String,
    session: &KernelSession,
) -> Option<ReadyMount> {
    let negotiation = session.negotiation()?;
    let entry = session.entry()?;
    let facts = session.facts();
    let (abi_major, abi_minor) = negotiation.abi_version();
    Some(ReadyMount {
        token,
        directory,
        receipt: MountReceipt {
            mount: facts.mount.owner_id(),
            root: facts.mount.root_serial(),
            mount_id: entry.id,
            device_major: entry.device.0,
            device_minor: entry.device.1,
            abi_major,
            abi_minor,
            offered: negotiation.offered_bits(),
            selected: negotiation.selected_bits(),
            max_write: negotiation.max_write,
            max_readahead: negotiation.max_readahead,
            max_background: negotiation.max_background,
            congestion_threshold: negotiation.congestion_threshold,
            page_size: negotiation.page_size,
            loops: u16::try_from(facts.loops.map_or(0, |loops| loops.entered)).unwrap_or(u16::MAX),
            abort_bound: facts.abort_bound,
        },
    })
}
