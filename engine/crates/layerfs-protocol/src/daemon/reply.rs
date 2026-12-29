//! Exact known control results and explicitly scoped status observations.
use crate::{
    daemon::{
        forced::{facts, forced, put_facts, put_forced},
        history::*,
        mount::{custody, mount, put_custody, put_mount, put_ready, ready},
    },
    daemon::{
        Activity, Answer, CleanupObservation, ControlCode, ControlRefusal, LocalObservation, Reply,
        WorkspaceStatus, HISTORY_WINDOW,
    },
    provision::install::ControlError,
    wire::{Reader, Writer},
};
use layerfs_history::PageResult;
const MAGIC: &[u8] = b"LFSA\x02";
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
            Reply::Cleanup { token, state } => {
                out.byte(16)?;
                put_token(&mut out, *token)?;
                out.byte(match state {
                    CleanupObservation::Live => 1,
                    CleanupObservation::Held => 2,
                    CleanupObservation::Queued => 3,
                    CleanupObservation::Gone => 4,
                })?;
            }
            #[cfg(windows)]
            Reply::WindowsNfs(value) => {
                out.byte(super::windows_nfs::ATTACHMENT_TAG)?;
                value.put(&mut out)?;
            }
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
            Reply::Committed(value) => {
                out.byte(2)?;
                put_outcome(&mut out, value)?;
            }
            Reply::MergeCommitted(value) => {
                out.byte(18)?;
                crate::daemon::commit::put_merged(&mut out, value)?;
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
                // The original record keeps its tag and bytes; a mount block
                // travels under its own tag, so no prefix of it is a valid record.
                out.byte(if value.kernel.is_some() { 13 } else { 3 })?;
                put_status(&mut out, value)?;
                if let Some(mount) = &value.kernel {
                    put_mount(&mut out, mount)?;
                }
            }
            Reply::Drained(token) => {
                out.byte(24)?;
                put_token(&mut out, *token)?;
            }
            Reply::Unmounted(token) => {
                out.byte(4)?;
                put_token(&mut out, *token)?;
            }
            Reply::Dirty(value) => {
                out.byte(22)?;
                crate::daemon::unmount::put_dirty(&mut out, value)?;
            }
            Reply::Forked(value) => {
                out.byte(5)?;
                put_binding(&mut out, value)?;
            }
            Reply::Branches(value) => {
                if value.records.len() > HISTORY_WINDOW as usize {
                    return Err(ControlError("branches result window"));
                }
                out.byte(17)?;
                out.put(&(value.records.len() as u16).to_be_bytes())?;
                for row in &value.records {
                    put_branch(&mut out, row)?;
                }
                put_cursor(&mut out, &value.continuation)?;
            }
            Reply::History(value) => {
                if value.records.len() > HISTORY_WINDOW as usize {
                    return Err(ControlError("history result window"));
                }
                out.byte(6)?;
                out.put(&(value.records.len() as u16).to_be_bytes())?;
                for row in &value.records {
                    put_commit(&mut out, row)?;
                }
                put_cursor(&mut out, &value.continuation)?;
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
                out.byte(u8::from(value.kernel.is_some()))?;
                if let Some(mount) = &value.kernel {
                    put_mount(&mut out, mount)?;
                }
            }
            Reply::Retained(value) => {
                // As for status: the original record keeps its tag, and forced
                // facts follow the same body (which ends in `force_admitted`,
                // #1242) under their own tag.
                out.byte(if value.forced.is_some() { 15 } else { 12 })?;
                put_custody(&mut out, value)?;
                if let Some(facts) = &value.forced {
                    put_facts(&mut out, facts)?;
                }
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
        let reply = match tag {
            17 => {
                let count = u16::from_be_bytes(input.array()?);
                if count > HISTORY_WINDOW {
                    return Err(ControlError("branches result window"));
                }
                let mut records = Vec::with_capacity(count as usize);
                for _ in 0..count {
                    records.push(branch(&mut input)?);
                }
                Reply::Branches(PageResult {
                    records,
                    continuation: cursor(&mut input)?,
                })
            }
            16 => {
                let token = token(&mut input)?;
                let state = match input.byte()? {
                    1 => CleanupObservation::Live,
                    2 => CleanupObservation::Held,
                    3 => CleanupObservation::Queued,
                    4 => CleanupObservation::Gone,
                    _ => return Err(ControlError("cleanup observation")),
                };
                Reply::Cleanup { token, state }
            }
            #[cfg(windows)]
            super::windows_nfs::ATTACHMENT_TAG => {
                Reply::WindowsNfs(super::WindowsNfsReply::read(&mut input)?)
            }
            9 => Reply::SessionEnded,
            8 => Reply::Hello(crate::daemon::hello::status(&mut input)?),
            1 => Reply::Bound {
                token: token(&mut input)?,
                binding: binding(&mut input)?,
            },
            2 => Reply::Committed(outcome(&mut input)?),
            18 => Reply::MergeCommitted(Box::new(crate::daemon::commit::merged(&mut input)?)),
            19 => Reply::Conflict(Box::new(crate::daemon::commit::report(&mut input)?)),
            20 => Reply::Sdk(crate::sdk::value(&mut input, 0)?),
            21 => Reply::SdkRefused(crate::sdk::refusal(&mut input)?),
            3 => Reply::Status(Box::new(status(&mut input)?)),
            13 => {
                let mut value = status(&mut input)?;
                value.kernel = Some(mount(&mut input)?);
                Reply::Status(Box::new(value))
            }
            4 => Reply::Unmounted(token(&mut input)?),
            24 => Reply::Drained(token(&mut input)?),
            22 => Reply::Dirty(Box::new(crate::daemon::unmount::dirty(&mut input)?)),
            5 => Reply::Forked(binding(&mut input)?),
            6 => {
                let count = u16::from_be_bytes(input.array()?);
                if count > HISTORY_WINDOW {
                    return Err(ControlError("history result window"));
                }
                let mut records = Vec::with_capacity(count as usize);
                for _ in 0..count {
                    records.push(commit(&mut input)?);
                }
                Reply::History(PageResult {
                    records,
                    continuation: cursor(&mut input)?,
                })
            }
            7 => Reply::Refused(refusal(&mut input)?),
            10 => Reply::Ready(Box::new(ready(&mut input)?)),
            11 => {
                let mut value = status(&mut input)?;
                if boolean(&mut input)? {
                    value.kernel = Some(mount(&mut input)?);
                }
                Reply::Located(Box::new(value))
            }
            12 => Reply::Retained(Box::new(custody(&mut input, false)?)),
            14 => Reply::ForceUnmounted(Box::new(forced(&mut input)?)),
            15 => {
                let mut value = custody(&mut input, true)?;
                value.forced = Some(facts(&mut input)?);
                Reply::Retained(Box::new(value))
            }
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
    out.put(&value.epoch.to_be_bytes())?;
    out.byte(u8::from(value.epoch_saturated))?;
    put_publication(out, &value.published)?;
    if value.local.is_some() == value.local_failure.is_some() {
        return Err(ControlError("engine observation disposition"));
    }
    out.byte(u8::from(value.local.is_some()))?;
    match (&value.local, &value.local_failure) {
        (Some(local), _) => {
            out.put(&local.revision.to_be_bytes())?;
            out.put(&local.active.to_be_bytes())?;
            put_generation(out, local.captured)?;
            put_generation(out, local.captured_revision)?;
            out.put(&local.base_root)?;
            out.put(&local.dirty_inodes.to_be_bytes())?;
            out.put(&local.dirty_directory_entries.to_be_bytes())?;
            out.byte(u8::from(local.closed))?;
            out.put(&local.base_readers.to_be_bytes())?;
        }
        (None, Some(failure)) => put_refusal(out, failure)?,
        (None, None) => unreachable!("checked engine observation disposition"),
    }
    Ok(())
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
    let epoch = u64::from_be_bytes(input.array()?);
    let epoch_saturated = boolean(input)?;
    let published = publication(input)?;
    let (local, local_failure) = if boolean(input)? {
        (
            Some(LocalObservation {
                revision: i64::from_be_bytes(input.array()?),
                active: i64::from_be_bytes(input.array()?),
                captured: generation(input)?,
                captured_revision: generation(input)?,
                base_root: input.array()?,
                dirty_inodes: u64::from_be_bytes(input.array()?),
                dirty_directory_entries: u64::from_be_bytes(input.array()?),
                closed: boolean(input)?,
                base_readers: u64::from_be_bytes(input.array()?),
            }),
            None,
        )
    } else {
        (None, Some(refusal(input)?))
    };
    Ok(WorkspaceStatus {
        token,
        binding,
        activity,
        epoch,
        epoch_saturated,
        published,
        local,
        local_failure,
        kernel: None,
    })
}
fn put_generation(out: &mut Writer, value: Option<i64>) -> Result<(), ControlError> {
    out.byte(u8::from(value.is_some()))?;
    if let Some(value) = value {
        out.put(&value.to_be_bytes())?;
    }
    Ok(())
}
fn generation(input: &mut Reader<'_>) -> Result<Option<i64>, ControlError> {
    if boolean(input)? {
        Ok(Some(i64::from_be_bytes(input.array()?)))
    } else {
        Ok(None)
    }
}
