//! Validation helpers for locate rows, positions, pack descriptors and frames.
use crate::{
    error::{StorageError, StorageResult},
    location::{LocatedObject, PackDomain, PackInfo},
    pack::layout,
    policy::SINGLETON_PACK_LIMIT,
};
use layerfs_content::{ObjectId, ObjectRole};
use std::collections::BTreeMap;

/// One locate page's rows, each asked for once and well formed: the role of
/// every object located.
pub(super) fn checked_rows(
    page: &[ObjectId],
    rows: &[LocatedObject],
) -> StorageResult<BTreeMap<ObjectId, ObjectRole>> {
    let mut seen = BTreeMap::new();
    for row in rows {
        let location = row.location;
        if page.binary_search(&location.object_id).is_err()
            || seen.insert(location.object_id, location.role).is_some()
            || location.pack_id != row.pack.pack_id
            || location.pack_id <= 0
            || bad_position(
                location.group_number,
                location.record_number,
                location.canonical_length,
            )
        {
            return Err(StorageError::Integrity("port locator"));
        }
        check_info(row.pack)?;
    }
    Ok(seen)
}

/// Whether a located position is out of bounds: a row's and a chain
/// member's alike (a member's length must also be at least one).
pub(in crate::read) fn bad_position(group: usize, record: usize, canonical_length: usize) -> bool {
    canonical_length > crate::policy::CANONICAL_LIMIT
        || group >= crate::policy::GROUP_COUNT_LIMIT
        || record >= crate::policy::RECORD_COUNT_LIMIT
}

pub(super) fn check_info(info: PackInfo) -> StorageResult<()> {
    if info.pack_id <= 0 || !(32..=SINGLETON_PACK_LIMIT).contains(&info.length) {
        return Err(StorageError::Integrity("port pack descriptor"));
    }
    if info.domain == PackDomain::Metadata && info.length > crate::policy::PACK_LIMIT {
        return Err(StorageError::Integrity("metadata pack bound"));
    }
    Ok(())
}

pub(super) fn validate_frame(info: PackInfo, body: &[u8]) -> StorageResult<()> {
    check_info(info)?;
    let header = layout::parse_header(body)?;
    if layout::declared_length(body)? != body.len()
        || PackDomain::for_lane(header.lane) != info.domain
    {
        return Err(StorageError::Integrity("sealed pack length/domain"));
    }
    Ok(())
}
