//! Additive forced-teardown records: dispositions, Commit knowledge and receipt.
use crate::{
    daemon::history::{outcome, put_outcome, put_token, token},
    daemon::WorkspaceToken,
    provision::install::ControlError,
    wire::{Reader, Writer},
};
use layerfs_history::CommitOutcome;
/// Result of the one abort write on the connection's own control.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum AbortDisposition {
    /// The one-byte write was accepted whole.
    Written = 1,
    /// The write returned another count; nothing further was attempted.
    Short = 2,
    /// The write returned an error; nothing further was attempted.
    Failed = 3,
}
/// Commit custody copied at forced admission; never settled by a later read.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CommitKnowledge {
    /// No Commit custody was retained; this is not a not-published verdict.
    Absent,
    /// Original known publication, kept even when local installation failed.
    Published(Box<CommitOutcome>),
    /// Original unknown custody, explicitly relinquished and still unknown.
    Unknown,
}
/// Engine cleanup state of the closed namespace, observed once.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum ForcedCleanup {
    /// The closed namespace's file is not deleted yet: a retained owner holds
    /// it or its deletion is pending.
    Held = 1,
    /// No local row remains.
    Gone = 2,
    /// The one observation failed; no state is claimed.
    Unobserved = 3,
}
/// Original acknowledgement of a forced terminal close: what the teardown
/// established. Its counters travel in the observation records, not here.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ForceUnmounted {
    /// Exact incarnation that was closed.
    pub token: WorkspaceToken,
    /// The abort write.
    pub abort: AbortDisposition,
    /// Commit knowledge at admission.
    pub commit: CommitKnowledge,
    /// Cleanup state after logical Close.
    pub cleanup: ForcedCleanup,
}
pub(crate) fn put_knowledge(out: &mut Writer, value: &CommitKnowledge) -> Result<(), ControlError> {
    match value {
        CommitKnowledge::Absent => out.byte(1)?,
        CommitKnowledge::Published(outcome) => {
            out.byte(2)?;
            put_outcome(out, outcome)?;
        }
        CommitKnowledge::Unknown => out.byte(3)?,
    }
    Ok(())
}
pub(crate) fn knowledge(input: &mut Reader<'_>) -> Result<CommitKnowledge, ControlError> {
    match input.byte()? {
        1 => Ok(CommitKnowledge::Absent),
        2 => Ok(CommitKnowledge::Published(Box::new(outcome(input)?))),
        3 => Ok(CommitKnowledge::Unknown),
        _ => Err(ControlError("Commit knowledge")),
    }
}
pub(crate) fn put_forced(out: &mut Writer, value: &ForceUnmounted) -> Result<(), ControlError> {
    put_token(out, value.token)?;
    out.byte(value.abort as u8)?;
    put_knowledge(out, &value.commit)?;
    out.byte(value.cleanup as u8)
}
pub(crate) fn forced(input: &mut Reader<'_>) -> Result<ForceUnmounted, ControlError> {
    let token = token(input)?;
    let abort = match input.byte()? {
        1 => AbortDisposition::Written,
        2 => AbortDisposition::Short,
        3 => AbortDisposition::Failed,
        _ => return Err(ControlError("abort disposition")),
    };
    let commit = knowledge(input)?;
    let cleanup = match input.byte()? {
        1 => ForcedCleanup::Held,
        2 => ForcedCleanup::Gone,
        3 => ForcedCleanup::Unobserved,
        _ => return Err(ControlError("forced cleanup")),
    };
    Ok(ForceUnmounted {
        token,
        abort,
        commit,
        cleanup,
    })
}
