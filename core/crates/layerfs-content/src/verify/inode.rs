//! Root placement, inode child summaries and kind-specific content/metadata.

use crate::error::{ContentError, ContentResult};
use crate::file::whole_file_payload;
use crate::filesystem::tree::attribute::{read_portable, AttributeReadWork};
use crate::filesystem::tree::directory::decode_directory_page;
use crate::filesystem::tree::inode::codec::filled_page;
use crate::filesystem::tree::inode::{
    decode_inode_page, lookup, InodePage, InodeReadWork, InodeTable,
};
use crate::filesystem::{FilesystemRoot, InodeIdentity, InodeScope, SymlinkTarget};
use crate::object::{AuthenticatedObjects, InodeKind, InodeValue};
use crate::policy::ConstructionPolicy;

pub(super) fn page(
    canonical: &[u8],
    reader: &dyn AuthenticatedObjects,
    policy: ConstructionPolicy,
    inode_scope: InodeScope,
    root_serial: Option<u64>,
) -> ContentResult<()> {
    match decode_inode_page(canonical)? {
        InodePage::Leaf { entries } => {
            // Reject every placement/identity before any content demand.
            for (serial, value) in &entries {
                InodeIdentity::new(inode_scope, *serial)?;
                value.validate(root_serial.map_or(
                    value.kind == crate::object::InodeKind::Directory
                        && value.namespace_ref_count == 0,
                    |root| *serial == root,
                ))?;
            }
            for (_, value) in entries {
                content(value, reader, policy)?;
            }
            Ok(())
        }
        InodePage::Branch {
            level,
            subtree_count,
            children,
        } => {
            for (maximum, _) in &children {
                InodeIdentity::new(inode_scope, *maximum)?;
            }
            let mut count = 0_u64;
            let mut previous = 0;
            for (maximum, id) in children {
                let canonical = reader.read_canonical(id)?;
                let child = decode_inode_page(&canonical)?;
                let bounds = match &child {
                    InodePage::Leaf { entries } => child_keys(entries, inode_scope, child.level())?,
                    InodePage::Branch { children, .. } => {
                        child_keys(children, inode_scope, child.level())?
                    }
                };
                super::children::check_child(
                    bounds,
                    child.level(),
                    level,
                    Some(&previous),
                    &maximum,
                    "inode child summary",
                )?;
                count = count
                    .checked_add(child.subtree_count())
                    .ok_or(ContentError::LengthOverflow)?;
                previous = maximum;
            }
            if count != subtree_count {
                return Err(ContentError::InvalidRecord("inode subtree summary"));
            }
            Ok(())
        }
    }
}

fn child_keys<V>(
    rows: &[(u64, V)],
    scope: InodeScope,
    level: u8,
) -> ContentResult<Option<(&u64, &u64)>> {
    for (serial, _) in rows {
        InodeIdentity::new(scope, *serial)?;
    }
    if !filled_page(rows.len(), level) {
        return Err(ContentError::NonCanonicalPagePartition);
    }
    Ok(super::children::bounds(rows))
}

pub(super) fn root(
    canonical: &[u8],
    reader: &dyn AuthenticatedObjects,
    policy: ConstructionPolicy,
    inode_scope: InodeScope,
    root_serial: u64,
) -> ContentResult<()> {
    let root = FilesystemRoot::decode(canonical)?;
    if root.scope() != inode_scope || root.root_inode().serial() != root_serial {
        return Err(ContentError::ScopeMismatch {
            what: "context filesystem root",
        });
    }
    let value = lookup(
        reader,
        InodeTable {
            root: root.inode_table(),
            root_serial,
        },
        root_serial,
        &mut InodeReadWork::default(),
    )?
    .ok_or(ContentError::InvalidRecord("filesystem root inode"))?;
    value.validate(true)?;
    content(value, reader, policy)
}

fn content(
    value: InodeValue,
    reader: &dyn AuthenticatedObjects,
    policy: ConstructionPolicy,
) -> ContentResult<()> {
    {
        let canonical = reader.read_canonical(value.content_root)?;
        match value.kind {
            InodeKind::RegularFile => {
                match whole_file_payload(&canonical)? {
                    Some(payload) => {
                        let limit = policy.capacities().whole_file_raw_limit;
                        if payload.is_empty() || payload.len() > limit {
                            return Err(ContentError::BoundedCapacityExceeded {
                                what: "context.whole_file",
                                limit: limit as u64,
                                actual: payload.len() as u64,
                            });
                        }
                    }
                    None => {
                        // A no-op edit can retain an existing FileState below
                        // the fresh-construction cutoff; do not reclassify it.
                        super::mapping::state(&canonical, reader)?;
                    }
                }
            }
            InodeKind::Directory => {
                decode_directory_page(&canonical)?;
            }
            InodeKind::Symlink => {
                SymlinkTarget::decode(&canonical)?;
            }
        }
    }
    read_portable(
        reader,
        value.metadata_root,
        value.kind,
        &mut AttributeReadWork::default(),
    )?;
    Ok(())
}
