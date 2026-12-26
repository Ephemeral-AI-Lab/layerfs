//! Record reconstruction: one stored record to its canonical object.
//!
//! Every intermediate is authenticated. The pack header and group directory are
//! validated before a body is touched, a compressed body is checked against its
//! declared decoded length, the record grammar is validated before use, and the
//! rebuilt canonical object must match the length recorded for its locator. A
//! corrupt record is an error and never selects another decoder. A PREFIX record
//! is decoded only against the exact base payload the resolver reconstructed and
//! authenticated; there is no trial decode and no fallback.

use layerfs_content::begin_whole_file_payload;
use layerfs_content::file::mapping::begin_chunk_object;
use layerfs_content::ObjectRole;

use crate::encoding::codec::{CodecProfile, DecompressionWorkspace};
use crate::encoding::delta::record;
use crate::error::{StorageError, StorageResult};
use crate::location::ObjectLocation;
use crate::pack::assemble::FULL_TAG as ORDINARY_FULL_TAG;
use crate::pack::layout::{record_range, GroupCodec, PackLane};
use crate::policy::{StorageCapacities, CANONICAL_LIMIT};

#[derive(Debug)]
struct DecodedEntry {
    body: Vec<u8>,
    touched: std::cell::Cell<u64>,
}

/// Bounded cache of decoded ordinary-lane group bodies, keyed by locator group.
///
/// One cache belongs to its supplied reader/save owner; dependency discovery and
/// reconstruction share it. Retention never exceeds DECODED_GROUP_CACHE_BYTES.
/// Only the least-recent entries needed for admission are released. Every
/// ordinary group is immutable before its locator is readable. A hit avoids
/// decompression but still undergoes the caller's frame/record/identity checks.
#[derive(Debug, Default)]
pub struct GroupCache {
    bodies: std::collections::BTreeMap<(i64, usize), DecodedEntry>,
    retained: usize,
    clock: std::cell::Cell<u64>,
}

impl GroupCache {
    /// An empty cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Borrows retained input and records its recency in this owner.
    pub fn get(&self, pack_id: i64, group_number: usize) -> Option<&[u8]> {
        let entry = self.bodies.get(&(pack_id, group_number))?;
        let next = self.clock.get().saturating_add(1);
        self.clock.set(next);
        entry.touched.set(next);
        Some(&entry.body)
    }

    /// Borrows retained input without recording recency: for a guess that
    /// must leave the cache as it found it (`read/hints.rs` `chain_ahead`).
    pub(crate) fn peek(&self, pack_id: i64, group_number: usize) -> Option<&[u8]> {
        self.bodies
            .get(&(pack_id, group_number))
            .map(|entry| entry.body.as_slice())
    }

    /// Retains decoded input within the same byte allowance, evicting the least
    /// recently used bodies. What the input is depends on the owner: a reader's
    /// or Save's cache holds bodies its decoding authenticated, while the
    /// private per-call cache of `read/hints.rs` `chain_ahead` (filled through
    /// `delta::read::cached_base`) holds unauthenticated bytes for guesses that
    /// nothing trusts; no other owner reads it and it is dropped when that call
    /// returns. Duplicate immutable input is idempotent; changed or oversized
    /// input fails.
    pub fn insert(
        &mut self,
        pack_id: i64,
        group_number: usize,
        body: Vec<u8>,
    ) -> StorageResult<()> {
        let limit = crate::policy::DECODED_GROUP_CACHE_BYTES;
        if pack_id <= 0 || body.is_empty() {
            return Err(StorageError::Integrity("decoded group cache input"));
        }
        if body.len() > limit {
            return Err(StorageError::CapacityExceeded {
                what: "decoded group cache",
                limit: limit as u64,
                actual: body.len() as u64,
            });
        }
        if let Some(prior) = self.get(pack_id, group_number) {
            if prior != body {
                return Err(StorageError::Integrity("immutable decoded group changed"));
            }
            return Ok(());
        }
        self.shrink(limit - body.len())?;
        let next = self.clock.get().saturating_add(1);
        self.clock.set(next);
        self.retained += body.len();
        self.bodies.insert(
            (pack_id, group_number),
            DecodedEntry {
                body,
                touched: std::cell::Cell::new(next),
            },
        );
        Ok(())
    }

    /// Releases the least recently used bodies until at most `limit` bytes
    /// are retained.
    pub(crate) fn shrink(&mut self, limit: usize) -> StorageResult<()> {
        while self.retained > limit {
            let victim = self
                .bodies
                .iter()
                .min_by_key(|(key, entry)| (entry.touched.get(), **key))
                .map(|(key, _)| *key)
                .ok_or(StorageError::Integrity("decoded group cache victim"))?;
            let entry = self
                .bodies
                .remove(&victim)
                .ok_or(StorageError::Integrity("decoded group cache victim"))?;
            self.retained -= entry.body.len();
        }
        Ok(())
    }

    /// Bytes of decoded bodies this cache currently retains.
    pub fn retained_bytes(&self) -> usize {
        self.retained
    }
}

pub(crate) fn decode_selected_group(
    selected: crate::encoding::GroupSlice<'_>,
    location: &ObjectLocation,
    capacities: &StorageCapacities,
    base: Option<&[u8]>,
    workspace: &mut DecompressionWorkspace,
    groups: &mut GroupCache,
    group_decodes: &mut u64,
) -> StorageResult<Vec<u8>> {
    let canonical_length = location.canonical_length;
    if canonical_length == 0 || canonical_length > CANONICAL_LIMIT {
        return Err(StorageError::Integrity("canonical length"));
    }
    let crate::encoding::GroupSlice {
        header,
        view,
        bytes: selected,
    } = selected;
    if selected.len() != view.end - view.start {
        return Err(StorageError::Integrity("selected group length"));
    }
    match header.lane {
        PackLane::Ordinary => {
            // A group body cached by this wave is served as it stands; otherwise it
            // is decompressed once and retained. Either way the length check below
            // still runs against the body this record is framed in, so a cached
            // body can never answer for a group whose decoded width differs.
            let body: &[u8] = match view.codec {
                GroupCodec::Raw => selected,
                GroupCodec::Zstandard => {
                    match groups.get(location.pack_id, location.group_number) {
                        Some(cached) => cached,
                        None => {
                            let decompressed =
                                workspace.decompress_group(selected, view.decoded_length)?;
                            *group_decodes = group_decodes.saturating_add(1);
                            groups.insert(location.pack_id, location.group_number, decompressed)?;
                            groups
                                .get(location.pack_id, location.group_number)
                                .ok_or(StorageError::Integrity("decoded group cache"))?
                        }
                    }
                }
            };
            if body.len() != view.decoded_length {
                return Err(StorageError::Integrity("group body length"));
            }
            let bytes = framed_record(body, location.record_number)?;
            if bytes.first() != Some(&ORDINARY_FULL_TAG) {
                return Err(StorageError::Integrity("record tag is not FULL"));
            }
            let canonical = bytes[1..].to_vec();
            if canonical.len() != canonical_length {
                return Err(StorageError::Integrity("ordinary record length"));
            }
            Ok(canonical)
        }
        PackLane::Chunk | PackLane::WholeFile | PackLane::Singleton => {
            let slice = crate::encoding::GroupSlice {
                header,
                view,
                bytes: selected,
            };
            let record = payload_record(slice, location)?;
            decode_payload_record(header.lane, record, location, capacities, base, workspace)
        }
    }
}

/// The framed record `location` names in one payload lane's group.
pub(crate) fn payload_record<'a>(
    selected: crate::encoding::GroupSlice<'a>,
    location: &ObjectLocation,
) -> StorageResult<&'a [u8]> {
    let raw = selected.view.codec == GroupCodec::Raw;
    match selected.header.lane {
        PackLane::Ordinary => Err(StorageError::Integrity("payload record lane")),
        PackLane::Chunk if !raw => Err(StorageError::Integrity("chunk group codec")),
        // The group's own directory carries the record boundaries, so the
        // record is extracted exactly as a chunk group's is.
        PackLane::WholeFile if !raw => Err(StorageError::Integrity("compact group codec")),
        PackLane::Singleton if !raw || location.record_number != 0 => {
            Err(StorageError::Integrity("singleton record framing"))
        }
        _ => framed_record(selected.bytes, location.record_number),
    }
}

/// The canonical object one payload record of `lane` ([`payload_record`])
/// holds, rebuilt against `base`, its base's payload.
pub(crate) fn decode_payload_record(
    lane: PackLane,
    bytes: &[u8],
    location: &ObjectLocation,
    capacities: &StorageCapacities,
    base: Option<&[u8]>,
    workspace: &mut DecompressionWorkspace,
) -> StorageResult<Vec<u8>> {
    // The compact whole-file record has no length fields of its own; `parse`
    // re-derives the raw length from the canonical length the locator records.
    let parsed = match lane {
        PackLane::Chunk => record::parse_chunk(bytes)?,
        _ => record::parse(lane, bytes, location.canonical_length)?,
    };
    let (begin, length): (fn(usize) -> _, _) = match (lane, location.role) {
        (PackLane::Chunk, _) => (begin_chunk_object, "chunk record length"),
        (PackLane::WholeFile, _) => (begin_whole_file_payload, "whole-file record length"),
        (_, ObjectRole::WholeFile) => (begin_whole_file_payload, "singleton record length"),
        (_, ObjectRole::Chunk) => (begin_chunk_object, "singleton record length"),
        _ => return Err(StorageError::Integrity("singleton record role")),
    };
    let canonical = decode_onto(lane, &parsed, base, capacities, workspace, begin)?;
    if canonical.len() != location.canonical_length {
        return Err(StorageError::Integrity(length));
    }
    Ok(canonical)
}

/// Rebuilds a record's canonical object in one buffer: `begin` writes the
/// framing with room for the payload, and the payload is written after it,
/// copied from a stored record or decompressed in place.
fn decode_onto(
    lane: PackLane,
    parsed: &record::ParsedRecord<'_>,
    base: Option<&[u8]>,
    capacities: &StorageCapacities,
    workspace: &mut DecompressionWorkspace,
    begin: fn(usize) -> layerfs_content::ContentResult<Vec<u8>>,
) -> StorageResult<Vec<u8>> {
    if record::is_stored(parsed.tag) {
        // A stored record is the payload: its bytes are taken as they stand,
        // and the declared raw length is checked against them rather than trusted.
        // No codec call is made and no base is consulted - a stored record that
        // carries one is a framing this reader refuses instead of guessing at.
        if base.is_some() {
            return Err(StorageError::Integrity("stored record with base bytes"));
        }
        if parsed.frame.len() != parsed.raw_length || parsed.raw_length == 0 {
            return Err(StorageError::Integrity("stored record length"));
        }
        let mut canonical = begin(parsed.raw_length)?;
        canonical.extend_from_slice(parsed.frame);
        return Ok(canonical);
    }
    let profile = match lane {
        PackLane::Chunk => CodecProfile::chunk(),
        _ => CodecProfile::whole_file(capacities),
    };
    match (parsed.tag == record::PREFIX_TAG, base) {
        (true, None) => return Err(StorageError::Integrity("prefix record without base bytes")),
        (false, Some(_)) => return Err(StorageError::Integrity("FULL record with base bytes")),
        _ => {}
    }
    if parsed.raw_length > profile.raw_limit() {
        return Err(StorageError::Integrity("Zstandard frame bounds"));
    }
    let mut canonical = begin(parsed.raw_length)?;
    workspace.decompress_onto(
        profile,
        parsed.frame,
        parsed.raw_length,
        base,
        &mut canonical,
    )?;
    Ok(canonical)
}

/// Number of framed records in one group body, with the group directory
/// validated exactly as [`framed_record`] validates it.
pub fn framed_record_count(group: &[u8]) -> StorageResult<usize> {
    if group.len() < 4 {
        return Err(StorageError::Integrity("group framing"));
    }
    let count = u32::from_le_bytes(
        group[..4]
            .try_into()
            .map_err(|_| StorageError::Integrity("group record count"))?,
    ) as usize;
    let ends = group
        .get(4..4 + 4 * count)
        .ok_or(StorageError::Integrity("group record directory"))?;
    record_range(count, ends, group.len(), 0)?;
    Ok(count)
}

/// Extracts one framed record from a group body.
pub fn framed_record(group: &[u8], ordinal: usize) -> StorageResult<&[u8]> {
    if group.len() < 4 {
        return Err(StorageError::Integrity("group framing"));
    }
    let count = u32::from_le_bytes(
        group[..4]
            .try_into()
            .map_err(|_| StorageError::Integrity("group record count"))?,
    ) as usize;
    let ends = group
        .get(4..4 + 4 * count)
        .ok_or(StorageError::Integrity("group record directory"))?;
    let (start, end) = record_range(count, ends, group.len(), ordinal)?;
    group
        .get(start..end)
        .ok_or(StorageError::Integrity("record range"))
}
