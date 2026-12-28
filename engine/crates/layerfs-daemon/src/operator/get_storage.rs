//! `backend.daemon.workspace.get_storage`: the overlay's own row counts.
use crate::{store::BoundWorkspace, workspace::Service};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store_service::{
    families::args::text,
    lookup::{self as args, Answer},
};
use std::sync::Arc;

/// The overlay's own row counts, read from its database alone (#508). Path
/// change counts are `null`: naming them walks the base tree, which costs
/// minutes on a large tree, and state reads call this for every Workspace.
/// `list_changed` names the changed paths on request.
pub(crate) fn overlay(service: &Service, args: &SdkValue) -> Answer {
    let workspace = selected(service, args)?;
    let op = workspace.operation().map_err(args::failed)?;
    let resources = op.overlay().resources().map_err(args::failed)?;
    let c = resources.counts;
    Ok(SdkValue::map([
        ("inodes", SdkValue::Int(c.inode_rows as i64)),
        ("entries", SdkValue::Int(c.directory_entry_rows as i64)),
        ("payload", SdkValue::Int(c.payload_bytes as i64)),
        ("metadata", SdkValue::Null),
        (
            "metadataRows",
            SdkValue::Int((c.inode_rows + c.directory_entry_rows + c.operation_record_rows) as i64),
        ),
        ("changes", SdkValue::Null),
    ]))
}

/// The Workspace mounted at the call's `path`.
pub(super) fn selected(
    service: &Service,
    args: &SdkValue,
) -> Result<Arc<BoundWorkspace>, SdkRefusal> {
    service
        .operator_workspace(text(args, "path")?)
        .map_err(|e| args::failed(format!("{e:?}")))
}
