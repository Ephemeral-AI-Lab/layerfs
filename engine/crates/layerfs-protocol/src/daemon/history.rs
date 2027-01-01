//! Reuse the typed History vocabulary for bounded control results.
use crate::{
    daemon::WorkspaceToken,
    provision::install::ControlError,
    wire::{Reader, Writer},
};
use layerfs_content::ObjectId;
use layerfs_history::{
    error::MovedState, BranchId, BranchRecord, BranchSnapshot, CommitId, CommitMeta, CommitOutcome,
    CommitRecord, CommitVia, HistoryName, LayerId, LayerStackId, NodeId, WorkspaceId,
    MAXIMUM_CALLER_BYTES, MAXIMUM_MESSAGE_BYTES,
};
pub(crate) fn history<T>(value: layerfs_history::HistoryResult<T>) -> Result<T, ControlError> {
    value.map_err(|_| ControlError("history control value"))
}
pub(crate) fn object(input: &mut Reader<'_>) -> Result<ObjectId, ControlError> {
    ObjectId::from_bytes(&input.array::<32>()?).map_err(|_| ControlError("object identity"))
}
pub(crate) fn boolean(input: &mut Reader<'_>) -> Result<bool, ControlError> {
    match input.byte()? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(ControlError("control boolean")),
    }
}
impl Reader<'_> {
    pub(super) fn optional<T>(
        &mut self,
        read: impl FnOnce(&mut Self) -> Result<T, ControlError>,
    ) -> Result<Option<T>, ControlError> {
        boolean(self)?.then(|| read(self)).transpose()
    }
}

impl Writer {
    pub(super) fn optional<T>(
        &mut self,
        value: Option<T>,
        write: impl FnOnce(&mut Self, T) -> Result<(), ControlError>,
    ) -> Result<(), ControlError> {
        self.byte(u8::from(value.is_some()))?;
        if let Some(value) = value {
            write(self, value)?;
        }
        Ok(())
    }
}

pub(crate) fn put_head(out: &mut Writer, value: Option<CommitId>) -> Result<(), ControlError> {
    out.optional(value, |out, id| out.put(&id.to_bytes()))
}
pub(crate) fn head(input: &mut Reader<'_>) -> Result<Option<CommitId>, ControlError> {
    input.optional(|input| history(CommitId::from_bytes(input.array()?)))
}
pub(crate) fn put_token(out: &mut Writer, value: WorkspaceToken) -> Result<(), ControlError> {
    if value.namespace <= 0 {
        return Err(ControlError("namespace token"));
    }
    out.put(&value.workspace.to_bytes())?;
    out.put(&value.namespace.to_be_bytes())
}
pub(crate) fn token(input: &mut Reader<'_>) -> Result<WorkspaceToken, ControlError> {
    let workspace = history(WorkspaceId::from_authority(input.array()?))?;
    let namespace = i64::from_be_bytes(input.array()?);
    if namespace <= 0 {
        return Err(ControlError("namespace token"));
    }
    Ok(WorkspaceToken {
        workspace,
        namespace,
    })
}
pub(crate) fn put_binding(out: &mut Writer, value: &BranchSnapshot) -> Result<(), ControlError> {
    let b = &value.branch;
    out.put(&b.id.to_bytes())?;
    out.put(&b.stack.to_bytes())?;
    out.blob(b.name.as_str().as_bytes())?;
    out.put(&b.base_layer.to_bytes())?;
    put_head(out, b.head_commit)?;
    put_node(out, b.forked_from)?;
    out.optional(value.head_root, |out, root| out.put(&root.to_bytes()))?;
    for id in [
        value.base_root,
        value.effective_root,
        value.scope,
        value.profile,
    ] {
        out.put(&id.to_bytes())?;
    }
    Ok(())
}
pub(crate) fn binding(input: &mut Reader<'_>) -> Result<BranchSnapshot, ControlError> {
    Ok(BranchSnapshot {
        branch: BranchRecord {
            id: history(BranchId::from_bytes(input.array()?))?,
            stack: history(LayerStackId::from_bytes(input.array()?))?,
            name: history(HistoryName::new(&input.text(63)?))?,
            base_layer: history(LayerId::from_bytes(input.array()?))?,
            head_commit: head(input)?,
            forked_from: node(input)?,
        },
        head_root: input.optional(object)?,
        base_root: object(input)?,
        effective_root: object(input)?,
        scope: object(input)?,
        profile: object(input)?,
    })
}
pub(crate) fn put_commit(out: &mut Writer, value: &CommitRecord) -> Result<(), ControlError> {
    out.put(&value.id.to_bytes())?;
    out.put(&value.stack.to_bytes())?;
    out.put(&value.root.to_bytes())?;
    put_head(out, value.parent)?;
    out.put(&value.base_layer.to_bytes())?;
    put_node(out, value.second_parent)?;
    put_meta(out, &value.meta)
}
pub(super) fn put_description(
    out: &mut Writer,
    message: Option<&str>,
    caller: Option<&str>,
) -> Result<(), ControlError> {
    for (text, limit, error) in [
        (message, MAXIMUM_MESSAGE_BYTES, "Commit message"),
        (caller, MAXIMUM_CALLER_BYTES, "Commit caller"),
    ] {
        out.optional(text, |out, text| {
            if text.len() > limit {
                return Err(ControlError(error));
            }
            out.blob(text.as_bytes())
        })?;
    }
    Ok(())
}

pub(super) fn description(
    input: &mut Reader<'_>,
) -> Result<(Option<String>, Option<String>), ControlError> {
    Ok((
        input.optional(|input| input.text(MAXIMUM_MESSAGE_BYTES))?,
        input.optional(|input| input.text(MAXIMUM_CALLER_BYTES))?,
    ))
}

/// Commit metadata: Branch, via, message, caller, merge origin and time.
pub(crate) fn put_meta(out: &mut Writer, value: &CommitMeta) -> Result<(), ControlError> {
    out.optional(value.branch, |out, branch| out.put(&branch.to_bytes()))?;
    out.byte(value.via.code())?;
    put_description(out, value.message.as_deref(), value.caller.as_deref())?;
    put_node(out, value.merged_from)?;
    out.put(&value.time_ms.to_be_bytes())?;
    for count in [
        value.statistics.logical,
        value.statistics.new_canonical,
        value.statistics.new_stored,
        value.statistics.new_metadata,
    ] {
        out.put(&count.to_be_bytes())?;
    }
    put_head(out, value.displaced)?;
    // Full decisions remain in the Store and the separate merge report. A
    // bounded typed history record discloses their omission explicitly.
    out.byte(u8::from(value.lww_truncated || !value.lww.is_empty()))
}
pub(crate) fn meta(input: &mut Reader<'_>) -> Result<CommitMeta, ControlError> {
    let branch = input.optional(|input| history(BranchId::from_bytes(input.array()?)))?;
    let via = history(CommitVia::from_code(input.byte()?))?;
    let (message, caller) = description(input)?;
    Ok(CommitMeta {
        branch,
        via,
        message,
        caller,
        merged_from: node(input)?,
        time_ms: i64::from_be_bytes(input.array()?),
        statistics: layerfs_history::CommitStatistics {
            logical: u64::from_be_bytes(input.array()?),
            new_canonical: u64::from_be_bytes(input.array()?),
            new_stored: u64::from_be_bytes(input.array()?),
            new_metadata: u64::from_be_bytes(input.array()?),
        },
        displaced: head(input)?,
        // A publisher's attempt stays in the Store: no reader of this record
        // derives a Commit identity from it (#776 R1).
        attempt: None,
        lww: Vec::new(),
        lww_truncated: boolean(input)?,
        // Like the decisions, the unit list stays in the Store.
        units: Vec::new(),
    })
}
pub(crate) fn put_node(out: &mut Writer, value: Option<NodeId>) -> Result<(), ControlError> {
    out.optional(value, |out, id| out.put(id.as_slice()))
}
pub(crate) fn node(input: &mut Reader<'_>) -> Result<Option<NodeId>, ControlError> {
    input.optional(|input| history(NodeId::from_slice(&input.array::<33>()?)))
}
pub(crate) fn commit(input: &mut Reader<'_>) -> Result<CommitRecord, ControlError> {
    Ok(CommitRecord {
        id: history(CommitId::from_bytes(input.array()?))?,
        stack: history(LayerStackId::from_bytes(input.array()?))?,
        root: object(input)?,
        parent: head(input)?,
        base_layer: history(LayerId::from_bytes(input.array()?))?,
        second_parent: node(input)?,
        meta: meta(input)?,
    })
}
pub(crate) fn put_outcome(out: &mut Writer, value: &CommitOutcome) -> Result<(), ControlError> {
    match value {
        CommitOutcome::Committed { record, displaced } => {
            out.byte(1)?;
            put_commit(out, record)?;
            put_head(out, *displaced)
        }
        CommitOutcome::UpToDate { head, root } => {
            out.byte(2)?;
            put_head(out, *head)?;
            out.put(&root.to_bytes())
        }
    }
}
pub(crate) fn outcome(input: &mut Reader<'_>) -> Result<CommitOutcome, ControlError> {
    match input.byte()? {
        1 => Ok(CommitOutcome::Committed {
            record: Box::new(commit(input)?),
            displaced: head(input)?,
        }),
        2 => Ok(CommitOutcome::UpToDate {
            head: head(input)?,
            root: object(input)?,
        }),
        _ => Err(ControlError("Commit outcome")),
    }
}
pub(crate) fn put_moved(out: &mut Writer, value: &MovedState) -> Result<(), ControlError> {
    put_head(out, value.expected_head)?;
    put_head(out, value.actual_head)?;
    out.put(&value.expected_base.to_bytes())?;
    out.put(&value.actual_base.to_bytes())
}
pub(crate) fn moved(input: &mut Reader<'_>) -> Result<MovedState, ControlError> {
    Ok(MovedState {
        expected_head: head(input)?,
        actual_head: head(input)?,
        expected_base: history(LayerId::from_bytes(input.array()?))?,
        actual_base: history(LayerId::from_bytes(input.array()?))?,
    })
}
