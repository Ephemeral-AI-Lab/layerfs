//! Bounded file-length facts from the owning Store catalogue and small file states.
use crate::{
    error::{StorageError, StorageResult},
    location::{ObjectLocation, Source},
    storage::Storage,
};
use layerfs_content::{file::mapping, policy::WHOLE_FILE_CANONICAL_OVERHEAD, ObjectId, ObjectRole};

/// Canonical lengths of `ids` in request order (#272): one authoritative
/// locate after `begin_demand`, so no hint-only length answers, and no body
/// fetched. `known` answers the caller's own objects (a Save's pending and
/// sealed ones) first, and only the rest are located. An absent id, or one
/// whose pack a per-object demand recorded failed, is no answer (`None`):
/// the read of it fails where it always did. The locate's own failure is
/// the caller's error, never followed by a second attempt.
pub(crate) fn canonical(
    storage: &Storage,
    ids: &[ObjectId],
    bind: bool,
    known: impl Fn(ObjectId) -> Option<usize>,
) -> StorageResult<Option<Vec<usize>>> {
    if ids.len() > storage.capacities().read_objects {
        return Err(StorageError::CapacityExceeded {
            what: "storage.canonical_lengths",
            limit: storage.capacities().read_objects as u64,
            actual: ids.len() as u64,
        });
    }
    storage.source.begin_demand(bind);
    let stored: Vec<ObjectId> = ids
        .iter()
        .copied()
        .filter(|id| known(*id).is_none())
        .collect();
    storage.source.locate(&stored)?;
    let mut lengths = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(length) = known(*id) {
            lengths.push(length);
            continue;
        }
        if storage.source.unpacked(*id).is_some() {
            return Ok(None);
        }
        match storage.source.location(*id, i64::MAX)? {
            Some(row) => lengths.push(row.canonical_length),
            None => return Ok(None),
        }
    }
    Ok(Some(lengths))
}

pub(super) fn read(
    storage: &Storage,
    ids: &[ObjectId],
    read_states: impl FnOnce(&[ObjectId]) -> StorageResult<Vec<Vec<u8>>>,
) -> StorageResult<Vec<u64>> {
    if ids.len() > storage.capacities().read_objects {
        return Err(StorageError::CapacityExceeded {
            what: "storage.file_lengths",
            limit: storage.capacities().read_objects as u64,
            actual: ids.len() as u64,
        });
    }
    storage.source.begin_demand(true);
    storage.source.locate(ids)?;
    let mut lengths = vec![0; ids.len()];
    let mut states = Vec::new();
    let mut positions = Vec::new();
    for (position, id) in ids.iter().enumerate() {
        let location = storage
            .source
            .location(*id, i64::MAX)?
            .ok_or(StorageError::ObjectMissing(*id))?;
        match location.role {
            ObjectRole::WholeFile => {
                lengths[position] = whole_file_length(storage, &location)?;
            }
            ObjectRole::FileState => {
                if location.canonical_length != mapping::FILE_STATE_CANONICAL_BYTES {
                    return Err(StorageError::Integrity("file-state length descriptor"));
                }
                states.push(*id);
                positions.push(position);
            }
            _ => return Err(layerfs_content::ContentError::WrongLogicalRole.into()),
        }
    }
    if !states.is_empty() {
        let canonical = read_states(&states)?;
        if canonical.len() != states.len() {
            return Err(StorageError::Integrity("file-state length cardinality"));
        }
        for (position, bytes) in positions.into_iter().zip(canonical) {
            lengths[position] = mapping::decode_file_state(&bytes)?.logical_len;
        }
    }
    Ok(lengths)
}

/// [`read`] with one result per requested position (#818 H6): an absent
/// id, a bad descriptor or role, and a file state that fails its own read
/// or decode are that id's result, the one its point read returns; the
/// demand's bound, its locate and a failure `read_states` cannot tie to one
/// state object fail the call.
pub(super) fn read_each(
    storage: &Storage,
    ids: &[ObjectId],
    read_states: impl FnOnce(&[ObjectId]) -> StorageResult<Vec<StorageResult<Vec<u8>>>>,
) -> StorageResult<Vec<StorageResult<u64>>> {
    if ids.len() > storage.capacities().read_objects {
        return Err(StorageError::CapacityExceeded {
            what: "storage.file_lengths",
            limit: storage.capacities().read_objects as u64,
            actual: ids.len() as u64,
        });
    }
    storage.source.begin_demand(true);
    let _per_object = storage.source.per_object();
    storage.source.locate(ids)?;
    let mut lengths = Vec::with_capacity(ids.len());
    let mut states = Vec::new();
    let mut positions = Vec::new();
    for (position, id) in ids.iter().enumerate() {
        if let Some(error) = storage.source.unpacked(*id) {
            lengths.push(Err(error));
            continue;
        }
        let Some(location) = storage.source.location(*id, i64::MAX)? else {
            lengths.push(Err(StorageError::ObjectMissing(*id)));
            continue;
        };
        lengths.push(match location.role {
            ObjectRole::WholeFile => whole_file_length(storage, &location),
            ObjectRole::FileState
                if location.canonical_length != mapping::FILE_STATE_CANONICAL_BYTES =>
            {
                Err(StorageError::Integrity("file-state length descriptor"))
            }
            ObjectRole::FileState => {
                states.push(*id);
                positions.push(position);
                Ok(0)
            }
            _ => Err(layerfs_content::ContentError::WrongLogicalRole.into()),
        });
    }
    if !states.is_empty() {
        let canonical = read_states(&states)?;
        if canonical.len() != states.len() {
            return Err(StorageError::Integrity("file-state length cardinality"));
        }
        for (position, bytes) in positions.into_iter().zip(canonical) {
            lengths[position] =
                bytes.and_then(|bytes| Ok(mapping::decode_file_state(&bytes)?.logical_len));
        }
    }
    Ok(lengths)
}

/// A whole file's length from its located canonical length, within the
/// construction's whole-file bound.
fn whole_file_length(storage: &Storage, location: &ObjectLocation) -> StorageResult<u64> {
    let length = location
        .canonical_length
        .checked_sub(WHOLE_FILE_CANONICAL_OVERHEAD)
        .filter(|length| {
            *length > 0
                && *length
                    <= storage
                        .policy()
                        .construction()
                        .capacities()
                        .whole_file_raw_limit
        })
        .ok_or(StorageError::Integrity("whole-file length descriptor"))?;
    Ok(length as u64)
}
