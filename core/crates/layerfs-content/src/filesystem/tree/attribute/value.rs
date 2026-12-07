//! Extent-only attribute value roots built from existing mapping bodies.
//!
//! An attribute value is a complete file representation, always carrying an
//! extent leaf: the regular-file small/large cutoff must not reclassify it, so a
//! four-byte mode value is stored exactly like any other extent-backed value. The
//! chunk payload, leaf and file-state objects are the existing canonical
//! grammars; no second CDC path is introduced. Owner decision 2026-10-18
//! (STORAGE_BATCH_SPEC section 4) made the inode value itself carry the
//! portable mode and mtime: the value's metadata field has a root form - an
//! attribute-tree root id, exactly this file's grammar - and an inline form
//! with the portable bytes inside the value and no tree at all.

use crate::error::{ContentError, ContentResult};
use crate::file::mapping::{
    encode_chunk_object, encode_file_state, encode_node, profile_id, ExtentNode, ExtentSlice,
    FileState,
};
use crate::filesystem::objects::FilesystemObjects;
use crate::object::{FinalizedObject, ObjectId, ObjectRole};

/// Emits one extent-only value root and returns its file-state identity.
///
/// The declared value bound applies here and not only on the read side: a value
/// this function accepts is one a bounded read can return whole, so a caller
/// cannot create an attribute the read path would refuse to hand back.
pub fn emit_value(objects: &mut FilesystemObjects<'_>, bytes: &[u8]) -> ContentResult<ObjectId> {
    if bytes.is_empty() {
        return Err(ContentError::InvalidRecord("attribute value"));
    }
    if bytes.len() > crate::filesystem::limits::MAXIMUM_ATTRIBUTE_VALUE_BYTES {
        return Err(ContentError::ObjectLimitExceeded {
            limit: crate::filesystem::limits::MAXIMUM_ATTRIBUTE_VALUE_BYTES,
            actual: bytes.len(),
        });
    }
    let payload = FinalizedObject::new(ObjectRole::Chunk, encode_chunk_object(bytes)?)?;
    let payload_id = objects.emit(payload)?;
    let length = u32::try_from(bytes.len()).map_err(|_| ContentError::LengthOverflow)?;
    let leaf = FinalizedObject::new(
        ObjectRole::ExtentLeaf,
        encode_node(
            &ExtentNode::Leaf {
                subtree_logical_bytes: u64::from(length),
                extents: vec![ExtentSlice::new(payload_id, 0, length)?],
            },
            true,
        )?,
    )?
    .with_references(vec![payload_id]);
    let leaf_id = objects.emit(leaf)?;
    let state = FinalizedObject::new(
        ObjectRole::FileState,
        encode_file_state(FileState {
            logical_len: u64::from(length),
            extent_count: 1,
            tree_level: 0,
            profile_id: profile_id(),
            mapping_root: leaf_id,
        })?,
    )?
    .with_references(vec![leaf_id]);
    objects.emit(state)
}

/// Reads one attribute value root completely, bounded by its declared length.
pub fn read_value(
    reader: &dyn crate::object::AuthenticatedObjects,
    root: ObjectId,
    maximum_bytes: usize,
) -> ContentResult<Vec<u8>> {
    use crate::file::mapping::{decode_file_state, read_range};
    let canonical = reader.read_canonical(root)?;
    let state = decode_file_state(&canonical)?;
    let length = usize::try_from(state.logical_len).map_err(|_| ContentError::LengthOverflow)?;
    if length > maximum_bytes {
        return Err(ContentError::ObjectLimitExceeded {
            limit: maximum_bytes,
            actual: length,
        });
    }
    let mut output = Vec::with_capacity(length);
    // An attribute value read has no timing scope of its own yet, so its mapping
    // waves run under a disabled node rather than under the caller's duration.
    layerfs_telemetry::timer::Timing::disabled("attributes.value", |scope| {
        read_range(reader, state, 0..length as u64, &mut output, scope)
    })
    .0?;
    if output.len() != length {
        return Err(ContentError::LengthMismatch {
            expected: state.logical_len,
            actual: output.len() as u64,
        });
    }
    Ok(output)
}

/// Reads multiple attribute value roots in batched canonical waves, falling back
/// to [`read_value`] for any multi-level or multi-extent value.
pub fn read_values_batch(
    reader: &dyn crate::object::AuthenticatedObjects,
    requests: &[(ObjectId, usize)],
) -> ContentResult<Vec<Vec<u8>>> {
    use crate::file::mapping::{
        decode_chunk_payload, decode_file_state, decode_node_with_context, ExtentNode,
    };
    use std::collections::BTreeMap;

    if requests.is_empty() {
        return Ok(Vec::new());
    }
    // Wave 1: unique FileState roots.
    let mut state_pos: BTreeMap<ObjectId, usize> = BTreeMap::new();
    let mut state_ids = Vec::new();
    for &(root, _) in requests {
        state_pos.entry(root).or_insert_with(|| {
            let p = state_ids.len();
            state_ids.push(root);
            p
        });
    }
    let state_bytes = reader.read_canonical_batch(&state_ids)?;
    if state_bytes.len() != state_ids.len() {
        return Err(ContentError::BatchCardinality {
            requested: state_ids.len(),
            returned: state_bytes.len(),
        });
    }
    let states: Vec<_> = state_bytes
        .iter()
        .map(|raw| decode_file_state(raw))
        .collect::<ContentResult<Vec<_>>>()?;

    let mut leaf_pos: BTreeMap<ObjectId, usize> = BTreeMap::new();
    let mut leaf_ids = Vec::new();
    let mut fast_entries: Vec<Option<(usize, usize)>> = vec![None; requests.len()];
    for (idx, &(root, max_bytes)) in requests.iter().enumerate() {
        let state = states[state_pos[&root]];
        let length =
            usize::try_from(state.logical_len).map_err(|_| ContentError::LengthOverflow)?;
        if length > max_bytes {
            return Err(ContentError::ObjectLimitExceeded {
                limit: max_bytes,
                actual: length,
            });
        }
        if state.tree_level == 0 && state.extent_count == 1 && length > 0 {
            let pos = *leaf_pos.entry(state.mapping_root).or_insert_with(|| {
                let p = leaf_ids.len();
                leaf_ids.push(state.mapping_root);
                p
            });
            fast_entries[idx] = Some((pos, length));
        }
    }

    // Wave 2: unique ExtentLeaf objects for single-extent level-0 values.
    let mut chunk_pos: BTreeMap<ObjectId, usize> = BTreeMap::new();
    let mut chunk_ids = Vec::new();
    let mut leaf_slices: Vec<Option<(usize, usize, usize)>> = vec![None; leaf_ids.len()];
    if !leaf_ids.is_empty() {
        let leaf_bytes = reader.read_canonical_batch(&leaf_ids)?;
        if leaf_bytes.len() != leaf_ids.len() {
            return Err(ContentError::BatchCardinality {
                requested: leaf_ids.len(),
                returned: leaf_bytes.len(),
            });
        }
        for (lpos, raw) in leaf_bytes.iter().enumerate() {
            if let ExtentNode::Leaf { extents, .. } = decode_node_with_context(raw, true)? {
                if extents.len() == 1 {
                    let ext = extents[0];
                    let cpos = *chunk_pos.entry(ext.payload_object_id()).or_insert_with(|| {
                        let p = chunk_ids.len();
                        chunk_ids.push(ext.payload_object_id());
                        p
                    });
                    leaf_slices[lpos] = Some((
                        cpos,
                        ext.source_offset() as usize,
                        ext.logical_length() as usize,
                    ));
                }
            }
        }
    }

    // Wave 3: unique Chunk payload objects.
    let chunk_bytes = if chunk_ids.is_empty() {
        Vec::new()
    } else {
        let bytes = reader.read_canonical_batch(&chunk_ids)?;
        if bytes.len() != chunk_ids.len() {
            return Err(ContentError::BatchCardinality {
                requested: chunk_ids.len(),
                returned: bytes.len(),
            });
        }
        bytes
    };

    let mut out = Vec::with_capacity(requests.len());
    for (idx, &(root, max_bytes)) in requests.iter().enumerate() {
        if let Some((lpos, length)) = fast_entries[idx] {
            if let Some((cpos, offset, ext_len)) = leaf_slices[lpos] {
                if ext_len == length {
                    let raw_value = crate::object::codec::decode_bytes_object(&chunk_bytes[cpos])?;
                    let payload = decode_chunk_payload(raw_value)?;
                    let end = offset
                        .checked_add(length)
                        .ok_or(ContentError::LengthOverflow)?;
                    if end <= payload.len() {
                        out.push(payload[offset..end].to_vec());
                        continue;
                    }
                }
            }
        }
        out.push(read_value(reader, root, max_bytes)?);
    }
    Ok(out)
}
