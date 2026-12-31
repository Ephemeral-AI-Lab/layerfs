//! Exact known control results and explicitly scoped status observations.
use crate::{
    daemon::{
        forced::{forced, knowledge, put_forced, put_knowledge},
        history::*,
        mount::{mount, put_mount, put_ready, ready},
    },
    daemon::{
        Activity, Answer, ControlCode, ControlRefusal, LocalObservation, Reply, WorkspaceStatus,
    },
    provision::install::ControlError,
    wire::{Reader, Writer},
};
const MAGIC: &[u8] = b"LFSA\x05";
impl Answer {
    /// Encodes one bounded original result; publication is independent of delivery.
    pub fn encode(&self) -> Result<Vec<u8>, ControlError> {
        if self.id == 0 {
            return Err(ControlError("control correlation"));
        }
        let mut out = Writer::new(MAGIC);
        out.put(&self.id.to_be_bytes())?;
        let reply = match &self.reply {
            Reply::Observed { reply, telemetry } => {
                out.byte(23)?;
                crate::sdk::put_value(&mut out, telemetry, 0)?;
                reply.as_ref()
            }
            reply => reply,
        };
        match reply {
            Reply::Observed { .. } => return Err(ControlError("nested observed reply")),
            Reply::SessionEnded => out.byte(9)?,
            Reply::Hello(value) => {
                out.byte(8)?;
                crate::daemon::hello::put_status(&mut out, value)?;
            }
            Reply::Bound { token, binding } => {
                out.byte(1)?;
                put_token(&mut out, *token)?;
                put_binding(&mut out, binding)?;
            }
            Reply::Committed {
                outcome,
                merged,
                folded,
            } => {
                out.byte(2)?;
                put_outcome(&mut out, outcome)?;
                out.byte(u8::from(*folded))?;
                out.byte(u8::from(merged.is_some()))?;
                if let Some(merged) = merged {
                    crate::daemon::commit::put_merged(&mut out, merged)?;
                }
            }
            Reply::Sdk(value) => {
                out.byte(20)?;
                crate::sdk::put_value(&mut out, value, 0)?;
            }
            Reply::SdkRefused(value) => {
                out.byte(21)?;
                crate::sdk::put_refusal(&mut out, value)?;
            }
            Reply::Conflict(value) => {
                out.byte(19)?;
                crate::daemon::commit::put_report(&mut out, value)?;
            }
            Reply::Status(value) => {
                out.byte(3)?;
                put_status(&mut out, value)?;
            }
            Reply::Drained(token) => {
                out.byte(24)?;
                put_token(&mut out, *token)?;
            }
            Reply::Revoked(token, ticket) => {
                out.byte(29)?;
                put_token(&mut out, *token)?;
                out.put(&ticket.to_be_bytes())?;
            }
            Reply::UnmountPending(token, commit) => {
                out.byte(28)?;
                put_token(&mut out, *token)?;
                put_knowledge(&mut out, commit)?;
            }
            Reply::Unmounted(token, commit) => {
                out.byte(4)?;
                put_token(&mut out, *token)?;
                put_knowledge(&mut out, commit)?;
            }
            Reply::Refused(value) => {
                out.byte(7)?;
                put_refusal(&mut out, value)?;
            }
            Reply::Ready(value) => {
                out.byte(10)?;
                put_ready(&mut out, value)?;
            }
            Reply::Located(value) => {
                out.byte(11)?;
                put_status(&mut out, value)?;
            }
            Reply::ForceUnmounted(value) => {
                out.byte(14)?;
                put_forced(&mut out, value)?;
            }
        }
        Ok(out.0)
    }
    /// Decodes exactly one correlated reply without interpreting later Store state.
    pub fn decode(bytes: &[u8]) -> Result<Self, ControlError> {
        let mut input = Reader::new(bytes, MAGIC)?;
        let id = u64::from_be_bytes(input.array()?);
        if id == 0 {
            return Err(ControlError("control correlation"));
        }
        let mut tag = input.byte()?;
        let telemetry = if tag == 23 {
            let telemetry = crate::sdk::value(&mut input, 0)?;
            tag = input.byte()?;
            Some(telemetry)
        } else {
            None
        };
        // 5, 6 and 17 belonged to replies removed in #1696; 16 belonged to
        // Cleanup removed in #469; 13, 18 and 25 to 27 were the Status,
        // Committed and Unmounted forms folded into tags 3, 2 and 4 (#469).
        // Never use them again.
        let reply = match tag {
            9 => Reply::SessionEnded,
            8 => Reply::Hello(crate::daemon::hello::status(&mut input)?),
            1 => Reply::Bound {
                token: token(&mut input)?,
                binding: binding(&mut input)?,
            },
            2 => Reply::Committed {
                outcome: outcome(&mut input)?,
                folded: boolean(&mut input)?,
                merged: match boolean(&mut input)? {
                    true => Some(Box::new(crate::daemon::commit::merged(&mut input)?)),
                    false => None,
                },
            },
            19 => Reply::Conflict(Box::new(crate::daemon::commit::report(&mut input)?)),
            20 => Reply::Sdk(crate::sdk::value(&mut input, 0)?),
            21 => Reply::SdkRefused(crate::sdk::refusal(&mut input)?),
            3 => Reply::Status(Box::new(status(&mut input)?)),
            4 => Reply::Unmounted(token(&mut input)?, knowledge(&mut input)?),
            29 => Reply::Revoked(token(&mut input)?, u64::from_be_bytes(input.array()?)),
            28 => Reply::UnmountPending(token(&mut input)?, knowledge(&mut input)?),
            24 => Reply::Drained(token(&mut input)?),
            7 => Reply::Refused(refusal(&mut input)?),
            10 => Reply::Ready(Box::new(ready(&mut input)?)),
            11 => Reply::Located(Box::new(status(&mut input)?)),
            // Tags 12 and 15 are retired. Never reinterpret an old teardown reply.
            14 => Reply::ForceUnmounted(Box::new(forced(&mut input)?)),
            _ => return Err(ControlError("control reply")),
        };
        input.finish()?;
        let reply = match telemetry {
            Some(telemetry) => Reply::Observed {
                reply: Box::new(reply),
                telemetry,
            },
            None => reply,
        };
        Ok(Self { id, reply })
    }
}
fn put_refusal(out: &mut Writer, value: &ControlRefusal) -> Result<(), ControlError> {
    if value.phase.len() > 64
        || value.detail.len() > 2048
        || (value.code == ControlCode::HeadMoved) != value.moved.is_some()
    {
        return Err(ControlError("control refusal fields"));
    }
    out.byte(match value.code {
        ControlCode::Busy => 1,
        ControlCode::HeadMoved => 2,
        ControlCode::Missing => 3,
        ControlCode::Capacity => 4,
        ControlCode::Invalid => 5,
        ControlCode::Failed => 6,
        ControlCode::Unknown => 7,
    })?;
    out.blob(value.phase.as_bytes())?;
    out.byte(u8::from(value.moved.is_some()))?;
    if let Some(moved) = &value.moved {
        put_moved(out, moved)?;
    }
    put_publication(out, &value.published)?;
    out.blob(value.detail.as_bytes())
}
fn refusal(input: &mut Reader<'_>) -> Result<ControlRefusal, ControlError> {
    let code = match input.byte()? {
        1 => ControlCode::Busy,
        2 => ControlCode::HeadMoved,
        3 => ControlCode::Missing,
        4 => ControlCode::Capacity,
        5 => ControlCode::Invalid,
        6 => ControlCode::Failed,
        7 => ControlCode::Unknown,
        _ => return Err(ControlError("control refusal code")),
    };
    let phase = input.text(64)?;
    let moved = if boolean(input)? {
        Some(moved(input)?)
    } else {
        None
    };
    if (code == ControlCode::HeadMoved) != moved.is_some() {
        return Err(ControlError("control conflict fields"));
    }
    Ok(ControlRefusal {
        code,
        phase,
        moved,
        published: publication(input)?,
        detail: input.text(2048)?,
    })
}
fn put_status(out: &mut Writer, value: &WorkspaceStatus) -> Result<(), ControlError> {
    put_token(out, value.token)?;
    put_binding(out, &value.binding)?;
    out.byte(match value.activity {
        Activity::Idle => 1,
        Activity::Committing => 2,
        Activity::Closing => 3,
        Activity::Uncertain => 4,
        Activity::LocalFailure => 5,
        Activity::Attaching => 6,
    })?;
    put_publication(out, &value.published)?;
    out.byte(u8::from(value.local.is_some()))?;
    if let Some(local) = &value.local {
        out.put(&local.base_root)?;
        out.put(&local.dirty_inodes.to_be_bytes())?;
        out.put(&local.dirty_directory_entries.to_be_bytes())?;
    }
    out.byte(u8::from(value.broken.is_some()))?;
    if let Some(cause) = &value.broken {
        out.blob(cause.as_bytes())?;
    }
    // One optional mount block, the same for Status and Located.
    out.byte(u8::from(value.kernel.is_some()))?;
    match &value.kernel {
        Some(mount) => put_mount(out, mount),
        None => Ok(()),
    }
}
fn status(input: &mut Reader<'_>) -> Result<WorkspaceStatus, ControlError> {
    let token = token(input)?;
    let binding = binding(input)?;
    let activity = match input.byte()? {
        1 => Activity::Idle,
        2 => Activity::Committing,
        3 => Activity::Closing,
        4 => Activity::Uncertain,
        5 => Activity::LocalFailure,
        6 => Activity::Attaching,
        _ => return Err(ControlError("control activity")),
    };
    let published = publication(input)?;
    let local = match boolean(input)? {
        true => Some(LocalObservation {
            base_root: input.array()?,
            dirty_inodes: u64::from_be_bytes(input.array()?),
            dirty_directory_entries: u64::from_be_bytes(input.array()?),
        }),
        false => None,
    };
    let broken = match boolean(input)? {
        true => Some(input.text(2048)?),
        false => None,
    };
    let kernel = match boolean(input)? {
        true => Some(mount(input)?),
        false => None,
    };
    Ok(WorkspaceStatus {
        token,
        binding,
        activity,
        published,
        local,
        broken,
        kernel,
    })
}
