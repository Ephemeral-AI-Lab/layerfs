//! Shared bounded object checker for both Store and Project audits.
use super::super::reader::{Reader, PACK_BYTES};
use super::super::{shared::ChunkFact, Options};
use crate::backend::error::BackendError;
use layerfs_content::file::mapping;
use layerfs_content::filesystem::{FilesystemRoot, InodeScope};
use layerfs_content::object::codec;
use layerfs_content::{ConstructionPolicy, FinalizedObject, ObjectId, ObjectRole};
use layerfs_storage::{location::ObjectLocation, StorageError, StorageResult};
use layerfs_telemetry::timer::Timing;

const CHILD_WAVE_REFS: usize = 2048;

pub(super) type Checked = StorageResult<Option<(Vec<ObjectId>, Option<StorageError>)>>;

/// Admit each primary object once. Only parents with children wait for
/// batched I/O. Core performs the same validation on cache hits and misses.
pub(super) fn check_items(
    reader: &Reader<'_>,
    ids: &[ObjectId],
    policy: ConstructionPolicy,
    options: Options<'_>,
    project: bool,
) -> Result<Vec<Checked>, BackendError> {
    // Preserve the inventory verdicts even when child reads evict locators.
    let rows: Vec<_> = ids.iter().map(|&id| (id, reader.location(id))).collect();
    reader.prefetch_delta_bases(ids);
    let mut out = Vec::with_capacity(ids.len());
    let mut parents = Vec::new();
    let mut refs = Vec::new();
    for (id, row) in rows {
        options.check()?;
        let index = out.len();
        out.push((|| {
            let Some(loc) = row? else {
                return if project {
                    Ok(None)
                } else {
                    Err(StorageError::Integrity("object locator missing"))
                };
            };
            if loc.object_id == id && reader.chunk_len(&loc).is_some() {
                return Ok(Some((Vec::new(), None)));
            }
            let object = admit_verified_one(reader, id, loc, policy)?;
            if loc.role == ObjectRole::Chunk {
                record_chunk_payload(reader, id, &object);
            } else {
                reader.record_canonical_meta(id, object.role(), loc.pack_id, object.canonical());
            }
            if object.references().is_empty() {
                validate_children(reader, &object, policy)?;
            } else {
                refs.extend_from_slice(object.references());
                parents.push((index, object));
            }
            Ok(Some((Vec::new(), None)))
        })());
        if refs.len() >= CHILD_WAVE_REFS || index + 1 == ids.len() {
            refs.sort_unstable();
            refs.dedup();
            reader.locations(&refs);
            // Keep each parent's child packs resident until Core has consumed
            // them. An extent can span many packs, so cache chunk proofs first.
            prepare_chunks(reader, &mut refs, policy, options)?;
            parents.sort_by_cached_key(|(_, p)| {
                p.references()
                    .iter()
                    .filter_map(|id| reader.cached_pack_id(id))
                    .min()
            });
            let mut rest = parents.as_slice();
            while !rest.is_empty() {
                let mut packs = std::collections::HashSet::new();
                let mut bytes = 0usize;
                refs.clear();
                let mut end = 0;
                for (_, p) in rest {
                    let start = refs.len();
                    for id in p.references() {
                        if let Some(loc) = reader.cached_location(id) {
                            if loc.role == ObjectRole::Chunk
                                || reader.shared_canonical(id).is_some()
                            {
                                continue;
                            }
                            if let Some(pack) =
                                reader.cached_pack(id).filter(|p| packs.insert(p.pack_id))
                            {
                                bytes = bytes.saturating_add(pack.length);
                            }
                            refs.push(*id);
                        }
                    }
                    if end > 0 && bytes > PACK_BYTES {
                        refs.truncate(start);
                        break;
                    }
                    end += 1;
                }
                reader.child_packs(&refs);
                reader.prefetch_delta_bases(&refs);
                reader.prefetch_file_state_roots(&refs);
                for (slot, parent) in &rest[..end] {
                    options.check()?;
                    out[*slot] = check_parent(reader, parent, policy, project);
                }
                rest = &rest[end..];
            }
            parents.clear();
            refs.clear();
        }
    }
    Ok(out)
}

fn check_parent(
    reader: &Reader<'_>,
    object: &FinalizedObject,
    policy: ConstructionPolicy,
    project: bool,
) -> Checked {
    let refs = object.references();
    if !project {
        for &child in refs {
            if !reader.has_one_location(child)? {
                return Err(StorageError::MissingDependency {
                    object: object.id(),
                    reference: child,
                });
            }
        }
        validate_children(reader, object, policy)?;
        return Ok(Some((Vec::new(), None)));
    }
    let children = refs.to_vec();
    match validate_children(reader, object, policy) {
        Ok(()) => Ok(Some((children, None))),
        Err(error) => finish_parent_error(reader, refs, children, error),
    }
}

/// Sort a deduplicated wave once. Adjacent children in the same pack
/// share its byte charge. Missing and invalid rows are handled by the
/// ordinary validator so speculative reads never establish a verdict.
fn prepare_chunks(
    reader: &Reader<'_>,
    refs: &mut Vec<ObjectId>,
    policy: ConstructionPolicy,
    options: Options<'_>,
) -> Result<(), BackendError> {
    refs.retain(|id| {
        reader
            .cached_location(id)
            .is_some_and(|loc| loc.role == ObjectRole::Chunk && reader.chunk_len(&loc).is_none())
    });
    refs.sort_unstable_by_key(|id| reader.cached_pack_id(id));
    let mut rest = refs.as_slice();
    while !rest.is_empty() {
        options.check()?;
        let (mut last, mut bytes, mut end) = (None, 0usize, 0);
        for id in rest {
            if let Some(pack) = reader.cached_pack(id).filter(|p| Some(p.pack_id) != last) {
                if end > 0 && bytes.saturating_add(pack.length) > PACK_BYTES {
                    break;
                }
                bytes = bytes.saturating_add(pack.length);
                last = Some(pack.pack_id);
            }
            end += 1;
        }
        let (wave, tail) = rest.split_at(end);
        reader.child_packs(wave);
        reader.prefetch_delta_bases(wave);
        for &id in wave {
            options.check()?;
            let Some(loc) = reader.cached_location(&id) else {
                continue;
            };
            if loc.role == ObjectRole::Chunk
                && loc.pack_id <= reader.ceiling()
                && loc.object_id == id
                && reader.chunk_len(&loc).is_none()
            {
                if let Ok(object) = admit_verified_one(reader, id, loc, policy) {
                    record_chunk_payload(reader, id, &object);
                }
            }
        }
        rest = tail;
    }
    Ok(())
}

fn finish_parent_error(
    reader: &Reader<'_>,
    refs: &[ObjectId],
    children: Vec<ObjectId>,
    error: StorageError,
) -> Checked {
    let mut missing = false;
    for child in refs {
        match reader.location(*child) {
            Ok(None) => missing = true,
            // A dangling locator is reported when we visit that child.
            Ok(Some(_)) | Err(StorageError::ObjectMissing(_)) => {}
            Err(e) => return Ok(Some((children, Some(e)))),
        }
    }
    Ok(Some((children, (!missing).then_some(error))))
}

fn chunk_payload_fact(object: &FinalizedObject) -> Option<ChunkFact> {
    let payload = codec::decode_bytes_object(object.canonical())
        .and_then(mapping::decode_chunk_payload)
        .ok()?;
    let payload_len = u32::try_from(payload.len()).ok()?;
    Some(ChunkFact {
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
