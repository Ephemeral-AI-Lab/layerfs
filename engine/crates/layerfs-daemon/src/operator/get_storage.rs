//! `backend.daemon.workspace.get_storage`: the overlay's own row counts.
use super::list_changes::selected;
use crate::workspace::Service;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store_service::lookup::{self as args, Answer};

/// The overlay's own row counts, read from its database alone (#508). Path
/// change counts are `null`: naming them walks the base tree, which costs
/// minutes on a large tree, and state reads call this for every Workspace.
/// `list_changes` pages the changed paths on request.
pub(crate) fn overlay(service: &Service, args: &SdkValue) -> Answer {
    let workspace = selected(service, args)?;
    let op = workspace.operation().map_err(args::failed)?;
    let resources = op.overlay().resources().map_err(args::failed)?;
    let c = resources.counts;
    #[cfg(target_os = "macos")]
    let (apfs_inodes, apfs_entries, apfs_payload) = {
        let path = layerfs_store_service::families::args::text(args, "path")?;
        match service
            .apfs_export_by_directory(path)
            .map_err(|e| args::failed(format!("{e:?}")))?
        {
            Some((apfs, _)) => {
                let diff = apfs.diff_summary().map_err(args::failed)?;
                (
                    diff.dirty_inodes,
                    diff.dirty_entries,
                    diff.dirty_payload_bytes,
                )
            }
            None => (0, 0, 0),
        }
    };
    #[cfg(not(target_os = "macos"))]
    let (apfs_inodes, apfs_entries, apfs_payload) = (0u64, 0u64, 0u64);
    let inodes = c.inode_rows.saturating_add(apfs_inodes);
    let entries = c.directory_entry_rows.saturating_add(apfs_entries);
    let payload = c.payload_bytes.saturating_add(apfs_payload);
    Ok(SdkValue::map([
        ("inodes", SdkValue::Int(inodes as i64)),
        ("entries", SdkValue::Int(entries as i64)),
        ("payload", SdkValue::Int(payload as i64)),
        ("metadata", SdkValue::Null),
        (
            "metadataRows",
            SdkValue::Int((inodes + entries + c.operation_record_rows) as i64),
        ),
        ("changes", SdkValue::Null),
    ]))
}
