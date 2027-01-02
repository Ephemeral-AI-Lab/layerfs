//! Shared bounded object checker for both Store and Project audits.
use super::super::reader::{Reader, PACK_BYTES};
use super::super::{observation::storage_outcome, shared::ChunkFact, Options, Outcome};
use crate::backend::error::BackendError;
use layerfs_content::file::mapping;
use layerfs_content::filesystem::{FilesystemRoot, InodeScope};
use layerfs_content::object::codec;
use layerfs_content::{ConstructionPolicy, FinalizedObject, ObjectId, ObjectRole};
use layerfs_storage::{location::ObjectLocation, StorageError, StorageResult};
use layerfs_telemetry::timer::Timing;
use std::collections::{BTreeMap, HashSet};

const CHILD_WAVE_REFS: usize = 2048;

pub(super) struct CheckItem {
    pub id: ObjectId,
    pub location: Option<ObjectLocation>,
    pub pre_error: Option<StorageError>,
}

pub(super) struct CheckedItem {
    pub outcome: StorageResult<Option<(Vec<ObjectId>, Option<StorageError>)>>,
}

pub(super) fn check_items(
    reader: &Reader<'_>,
    items: Vec<CheckItem>,
    policy: ConstructionPolicy,
    options: Options<'_>,
    project_suppress_missing: bool,
) -> Result<Vec<CheckedItem>, BackendError> {
    let ids: Vec<ObjectId> = items.iter().map(|i| i.id).collect();
    reader.prefetch_delta_bases(&ids);
    let mut out: Vec<_> = items
        .iter()
        .map(|_| CheckedItem {
            outcome: Ok(Some((Vec::new(), None))),
        })
        .collect();
    let (mut with_refs, mut extent_leaves) = (Vec::new(), Vec::new());

    for (index, item) in items.into_iter().enumerate() {
        options.check()?;
        if let Some(error) = item.pre_error {
            out[index].outcome = Err(error);
            continue;
        }
        let location = match item.location {
            Some(loc) => loc,
            None => match reader.location(item.id) {
                Ok(Some(loc)) => loc,
                Ok(None) if project_suppress_missing => {
                    out[index].outcome = Ok(None);
                    continue;
                }
                Ok(None) => {
                    out[index].outcome = Err(StorageError::Integrity("object locator missing"));
                    continue;
                }
                Err(error) => {
                    out[index].outcome = Err(error);
                    continue;
                }
            },
        };
        if is_valid_chunk_fact(reader, &item.id, &location) {
            continue;
        }
        match admit_one(reader, item.id, location, policy, options) {
            Ok(object) => {
                if object.role() == ObjectRole::Chunk {
                    record_chunk_payload(reader, item.id, &object);
                } else {
                    reader.record_canonical_meta(
                        item.id,
                        object.role(),
                        location.pack_id,
                        object.canonical(),
                    );
                }
                if object.references().is_empty() {
                    // Cut 1: run required local checks (e.g. DirectoryLeaf inode serial bounds).
                    if let Err(error) = validate_children(reader, &object, policy) {
                        out[index].outcome = Err(error);
                    }
                } else if object.role() == ObjectRole::ExtentLeaf {
                    extent_leaves.push((index, object));
                } else {
                    with_refs.push((index, object));
                }
            }
            Err(error) => {
                if location.role == ObjectRole::Chunk && location.pack_id <= reader.ceiling() {
                    let fact = if storage_outcome(&error) == Outcome::Unknown {
                        ChunkFact::Unknown
                    } else {
                        ChunkFact::Fail
                    };
                    reader.record_chunk_fact(item.id, fact);
                }
                out[index].outcome = Err(error);
            }
        }
        options.check()?;
    }

    check_extent_leaves(
        reader,
        extent_leaves,
        policy,
        options,
        project_suppress_missing,
        &mut out,
    )?;
    check_ref_objects(
        reader,
        with_refs,
        policy,
        options,
        project_suppress_missing,
        &mut out,
    )?;
    Ok(out)
}

fn next_wave(objects: &[(usize, FinalizedObject)], start: usize) -> (usize, Vec<ObjectId>) {
    let (mut refs, mut seen, mut end) = (Vec::new(), HashSet::new(), start);
    while end < objects.len() {
        let cur = objects[end].1.references();
        let added = cur.iter().filter(|id| !seen.contains(*id)).count();
        if end > start && seen.len() + added > CHILD_WAVE_REFS {
            break;
        }
        for &child in cur {
            if seen.insert(child) {
                refs.push(child);
            }
        }
        end += 1;
    }
    (end, refs)
}

fn pack_sub_wave<'a, 'b, T>(
    reader: &Reader<'_>,
    items: &'a [T],
    start: usize,
    refs_of: impl Fn(&'a T) -> &'b [ObjectId],
) -> (usize, Vec<ObjectId>) {
    let (mut packs, mut bytes, mut sub_refs, mut end) =
        (BTreeMap::new(), 0usize, Vec::new(), start);
    while end < items.len() {
        let refs = refs_of(&items[end]);
        let needed = reader.child_pack_map(refs);
        let added: usize = needed
            .iter()
            .filter(|(pid, _)| !reader.is_local_pack_resident(**pid) && !packs.contains_key(*pid))
            .map(|(_, len)| *len)
            .sum();
        if end > start && bytes.saturating_add(added) > PACK_BYTES {
            break;
        }
        for (pid, len) in needed {
            if !reader.is_local_pack_resident(pid) && packs.insert(pid, len).is_none() {
                bytes = bytes.saturating_add(len);
            }
        }
        sub_refs.extend_from_slice(refs);
        end += 1;
    }
    sub_refs.sort_unstable();
    sub_refs.dedup();
    (end, sub_refs)
}

fn check_ref_objects(
    reader: &Reader<'_>,
    with_refs: Vec<(usize, FinalizedObject)>,
    policy: ConstructionPolicy,
    options: Options<'_>,
    suppress_missing: bool,
    out: &mut [CheckedItem],
) -> Result<(), BackendError> {
    let mut start = 0;
    while start < with_refs.len() {
        options.check()?;
        let (end, wave_refs) = next_wave(&with_refs, start);
        reader.locations(&wave_refs);
        let mut todo = Vec::new();
        for (offset, (out_idx, object)) in with_refs[start..end].iter().enumerate() {
            options.check()?;
            let missing = if suppress_missing {
                None
            } else {
                object
                    .references()
                    .iter()
                    .find_map(|child| match reader.has_one_location(*child) {
                        Ok(true) => None,
                        Ok(false) => Some(StorageError::MissingDependency {
                            object: object.id(),
                            reference: *child,
                        }),
                        Err(e) => Some(e),
                    })
            };
            if let Some(err) = missing {
                out[*out_idx].outcome = Err(err);
            } else {
                let first_pack = object
                    .references()
                    .iter()
                    .filter_map(|c| reader.cached_pack_id(c))
                    .min();
                todo.push((start + offset, first_pack));
            }
        }
        todo.sort_by_key(|&(_, p)| p);
        let mut pos = 0;
        while pos < todo.len() {
            options.check()?;
            let (sub_end, sub_refs) = pack_sub_wave(reader, &todo, pos, |&(idx, _)| {
                with_refs[idx].1.references()
            });
            reader.child_packs(&sub_refs);
            reader.prefetch_delta_bases(&sub_refs);
            reader.prefetch_file_state_roots(&sub_refs);
            for &(ref_idx, _) in &todo[pos..sub_end] {
                options.check()?;
                let (out_idx, object) = &with_refs[ref_idx];
                let children = if suppress_missing {
                    object.references().to_vec()
                } else {
                    Vec::new()
                };
                out[*out_idx].outcome = match validate_children(reader, object, policy) {
                    Ok(()) => Ok(Some((children, None))),
                    Err(error) => finish_parent_error(
                        reader,
                        object.references(),
                        children,
                        error,
                        suppress_missing,
                    ),
                };
            }
            pos = sub_end;
        }
        start = end;
    }
    Ok(())
}

fn check_extent_leaves(
    reader: &Reader<'_>,
    leaves: Vec<(usize, FinalizedObject)>,
    policy: ConstructionPolicy,
    options: Options<'_>,
    suppress_missing: bool,
    out: &mut [CheckedItem],
) -> Result<(), BackendError> {
    let mut start = 0;
    while start < leaves.len() {
        options.check()?;
        let (end, wave_refs) = next_wave(&leaves, start);
        reader.locations(&wave_refs);
        let (mut to_decode, mut seen) = (Vec::new(), HashSet::new());
        for &cid in &wave_refs {
            match (reader.has_one_location(cid), reader.cached_location(&cid)) {
                (Ok(true), Some(loc))
                    if loc.role == ObjectRole::Chunk && loc.pack_id <= reader.ceiling() =>
                {
                    if !is_valid_chunk_fact(reader, &cid, &loc)
                        && reader.chunk_fact(&cid).is_none()
                        && seen.insert(cid)
                    {
                        to_decode.push((cid, loc));
                    }
                }
                (Ok(false), None) if reader.chunk_fact(&cid).is_none() => {
                    reader.record_chunk_fact(cid, ChunkFact::Missing);
                }
                _ => {}
            }
        }
        to_decode.sort_by_key(|(_, loc)| loc.pack_id);
        let mut pos = 0;
        while pos < to_decode.len() {
            options.check()?;
            let (sub_end, sub_ids) = pack_sub_wave(reader, &to_decode, pos, |(cid, _)| {
                std::slice::from_ref(cid)
            });
            reader.child_packs(&sub_ids);
            reader.prefetch_delta_bases(&sub_ids);
            for &(cid, loc) in &to_decode[pos..sub_end] {
                options.check()?;
                let fact = match admit_one(reader, cid, loc, policy, options) {
                    Ok(object) => chunk_payload_fact(&object).unwrap_or(ChunkFact::Fail),
                    Err(e) if storage_outcome(&e) == Outcome::Unknown => ChunkFact::Unknown,
                    Err(_) => ChunkFact::Fail,
                };
                reader.record_chunk_fact(cid, fact);
            }
            pos = sub_end;
        }
        for (out_idx, object) in &leaves[start..end] {
            options.check()?;
            let children = if suppress_missing {
                object.references().to_vec()
            } else {
                Vec::new()
            };
            out[*out_idx].outcome =
                match verify_extent_leaf(reader, object, policy, suppress_missing) {
                    Ok(()) => Ok(Some((children, None))),
                    Err(error) => finish_parent_error(
                        reader,
                        object.references(),
                        children,
                        error,
                        suppress_missing,
                    ),
                };
        }
        start = end;
    }
    Ok(())
}

fn verify_extent_leaf(
    reader: &Reader<'_>,
    object: &FinalizedObject,
    policy: ConstructionPolicy,
    suppress_missing: bool,
) -> StorageResult<()> {
    let mapping::ExtentNode::Leaf { extents, .. } = mapping::decode_node(object.canonical())?
    else {
        return Err(StorageError::Integrity("expected extent leaf"));
    };
    for extent in extents {
        let cid = extent.payload_object_id();
        if !suppress_missing && !reader.has_one_location(cid)? {
            return Err(StorageError::MissingDependency {
                object: object.id(),
                reference: cid,
            });
        }
        let Some(payload_len) =
            reader
                .cached_location(&cid)
                .and_then(|loc| match reader.chunk_fact(&cid) {
                    Some(ChunkFact::Valid {
                        canonical_len,
                        payload_len,
                    }) if loc.role == ObjectRole::Chunk
                        && loc.pack_id <= reader.ceiling()
                        && canonical_len == loc.canonical_length =>
                    {
                        Some(payload_len)
                    }
                    _ => None,
                })
        else {
            return validate_children(reader, object, policy);
        };
        let end = extent
            .source_offset()
            .checked_add(extent.logical_length())
            .ok_or(layerfs_content::ContentError::LengthOverflow)?;
        if u64::from(end) > u64::from(payload_len) {
            return Err(
                layerfs_content::ContentError::InvalidRecord("extent payload slice").into(),
            );
        }
    }
    Ok(())
}

fn finish_parent_error(
    reader: &Reader<'_>,
    refs: &[ObjectId],
    children: Vec<ObjectId>,
    error: StorageError,
    suppress_missing: bool,
) -> StorageResult<Option<(Vec<ObjectId>, Option<StorageError>)>> {
    if !suppress_missing {
        return Err(error);
    }
    let mut missing = false;
    for child in refs {
        match reader.location(*child) {
            Ok(None) => missing = true,
            Ok(Some(_)) => {}
            Err(e) => return Ok(Some((children, Some(e)))),
        }
    }
    Ok(Some((children, (!missing).then_some(error))))
}

pub(super) fn is_valid_chunk_fact(
    reader: &Reader<'_>,
    id: &ObjectId,
    loc: &ObjectLocation,
) -> bool {
    loc.role == ObjectRole::Chunk
        && loc.pack_id <= reader.ceiling()
        && matches!(reader.chunk_fact(id), Some(ChunkFact::Valid { canonical_len, .. }) if canonical_len == loc.canonical_length)
}

fn chunk_payload_fact(object: &FinalizedObject) -> Option<ChunkFact> {
    let payload = codec::decode_bytes_object(object.canonical())
        .and_then(mapping::decode_chunk_payload)
        .ok()?;
    let payload_len = u32::try_from(payload.len()).ok()?;
    Some(ChunkFact::Valid {
        canonical_len: object.canonical_len(),
        payload_len,
    })
}

fn record_chunk_payload(reader: &Reader<'_>, id: ObjectId, object: &FinalizedObject) {
    if let Some(fact) = chunk_payload_fact(object) {
        reader.record_chunk_fact(id, fact);
    }
}

fn validate_children(
    reader: &Reader<'_>,
    object: &FinalizedObject,
    policy: ConstructionPolicy,
) -> StorageResult<()> {
    Timing::disabled("diagnostic.context", |t| {
        object.validate_stored_children(reader, policy, t.child("context"))
    })
    .0
    .map_err(Into::into)
}

fn admit_one(
    reader: &Reader<'_>,
    id: ObjectId,
    location: ObjectLocation,
    policy: ConstructionPolicy,
    options: Options<'_>,
) -> StorageResult<FinalizedObject> {
    options
        .check()
        .map_err(|_| StorageError::Integrity("diagnostic deadline"))?;
    admit_verified_one(reader, id, location, policy)
}

pub(super) fn admit_verified_one(
    reader: &Reader<'_>,
    id: ObjectId,
    location: ObjectLocation,
    policy: ConstructionPolicy,
) -> StorageResult<FinalizedObject> {
    let verified = reader.resolve_verified(location)?;
    if verified.id() != id || verified.len() != location.canonical_length {
        return Err(StorageError::Integrity("canonical length"));
    }
    let scope = if location.role == ObjectRole::FilesystemRoot {
        FilesystemRoot::decode(verified.as_bytes())?.scope()
    } else {
        InodeScope::from_object(ObjectId::for_bytes(b"diagnostic-local-grammar"))
    };
    Timing::disabled("diagnostic.admit", |t| {
        FinalizedObject::admit_verified(verified, location.role, policy, scope, t.child("admit"))
            .map_err(StorageError::from)
    })
    .0
}
