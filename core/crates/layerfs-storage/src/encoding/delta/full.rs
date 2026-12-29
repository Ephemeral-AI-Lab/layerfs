//! FULL representations and the shared per-object raw payload view.
//!
//! A FULL record reconstructs its canonical object without any delta base. It may
//! be compressed: chunk and whole-file payloads carry a prefix-capable frame,
//! while mapping pages are stored as exact canonical bytes inside an ordinary
//! group. Nothing here selects a representation and nothing here retries: a failed
//! codec call is returned as a failure. A whole-file record whose planned compact
//! form cannot fit a normal pack is planned into the singleton lane instead, with
//! the same frame bytes and the same FULL/PREFIX choice.

use layerfs_content::file::mapping::{decode_chunk_payload, CHUNK_MAGIC};
use layerfs_content::{whole_file_payload, ObjectId, ObjectRole};

use crate::encoding::codec::{CodecProfile, CompressionWorkspace};
use crate::encoding::delta::record;
use crate::error::{StorageError, StorageResult};
use crate::pack::assemble::FULL_TAG;
use crate::pack::layout::{
    directory_capacity, PackLane, DIRECTORY_ENTRY_LEN, HEADER_LEN, WHOLE_FILE_COMPACT_DROP,
};
use crate::policy::{StorageCapacities, CANONICAL_LIMIT};
use crate::save::SaveProfile;

/// One framed record ready to join a group.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EncodedRecord {
    /// Lane the record belongs to.
    pub lane: PackLane,
    /// Record bytes in their lane's grammar.
    pub record: Vec<u8>,
    /// Canonical object length this record reconstructs.
    pub canonical_length: usize,
    /// Raw payload length, or the canonical length when the record is unframed.
    pub raw_length: usize,
    /// Direct physical base, absent for a FULL record.
    pub base: Option<ObjectId>,
    /// Delta records from this one down to its chain's FULL record, as the
    /// selection that chose `base` counted them; 0 for a FULL record.
    pub depth: u8,
}

impl EncodedRecord {
    /// Stored width of this record in its lane's grammar.
    pub fn width(&self) -> usize {
        self.record.len()
    }

    /// What a read charges the chain's encoded budget for this **payload** record
    /// (whole-file, chunk or singleton lane) once its group is assembled: the
    /// compact whole-file lane drops its two length fields there, so its record is
    /// narrower than its grammar's width. This serves payload selection only. It
    /// is not the charge for an ordinary-lane record, which a reader charges, in a
    /// compressed group, the group's whole decoded body.
    pub fn charged_width(&self) -> usize {
        match self.lane {
            PackLane::WholeFile => self.width().saturating_sub(WHOLE_FILE_COMPACT_DROP),
            _ => self.width(),
        }
    }

    /// True when this record carries its payload verbatim.
    ///
    /// Read from the record's own tag rather than from a field beside it: the tag
    /// is what a reader dispatches on, so a count taken here is a count of records
    /// a reader will take the stored path for. The ordinary and pooled lanes frame
    /// no payload, and their records carry no payload tag.
    pub fn is_stored(&self) -> bool {
        matches!(
            self.lane,
            PackLane::WholeFile | PackLane::Chunk | PackLane::Singleton
        ) && self
            .record
            .first()
            .is_some_and(|tag| record::is_stored(*tag))
    }
}

/// Borrows the raw payload a role's records are framed against.
pub fn raw_payload(canonical: &[u8], role: ObjectRole) -> StorageResult<&[u8]> {
    match role {
        ObjectRole::WholeFile => whole_file_payload(canonical)?.ok_or(StorageError::Integrity(
            "whole-file role with a foreign payload",
        )),
        ObjectRole::Chunk => {
            let value = layerfs_content::object::codec::decode_bytes_object(canonical)?;
            if !value.starts_with(CHUNK_MAGIC) {
                return Err(StorageError::Integrity(
                    "chunk role with a non-chunk payload",
                ));
            }
            Ok(decode_chunk_payload(value)?)
        }
        ObjectRole::ExtentLeaf
        | ObjectRole::ExtentBranch
        | ObjectRole::FileState
        | ObjectRole::DirectoryLeaf
        | ObjectRole::DirectoryBranch
        | ObjectRole::InodeBranch
        | ObjectRole::FilesystemRoot
        | ObjectRole::AttributeLeaf
        | ObjectRole::AttributeBranch
        | ObjectRole::Symlink => Err(StorageError::Integrity("role is stored unframed")),
        ObjectRole::InodeLeaf => Err(StorageError::Integrity(
            "pooled metadata leaf is stored by its own lane",
        )),
    }
}

/// Encodes the supported FULL record for one finalized canonical object.
pub fn encode_full(
    canonical: &[u8],
    role: ObjectRole,
    capacities: &StorageCapacities,
    workspace: &mut CompressionWorkspace,
    profile: &mut SaveProfile,
) -> StorageResult<EncodedRecord> {
    encode_representation(canonical, role, capacities, workspace, None, profile)
}

/// Encodes a PREFIX record against one direct base payload.
pub fn encode_prefix(
    canonical: &[u8],
    role: ObjectRole,
    base_id: ObjectId,
    base_raw: &[u8],
    capacities: &StorageCapacities,
    workspace: &mut CompressionWorkspace,
    profile: &mut SaveProfile,
) -> StorageResult<EncodedRecord> {
    encode_representation(
        canonical,
        role,
        capacities,
        workspace,
        Some((base_id, base_raw)),
        profile,
    )
}

fn encode_representation(
    canonical: &[u8],
    role: ObjectRole,
    capacities: &StorageCapacities,
    workspace: &mut CompressionWorkspace,
    prefix: Option<(ObjectId, &[u8])>,
    profile_state: &mut SaveProfile,
) -> StorageResult<EncodedRecord> {
    if canonical.is_empty() || canonical.len() > CANONICAL_LIMIT {
        return Err(StorageError::CapacityExceeded {
            what: "encoding.canonical_length",
            limit: CANONICAL_LIMIT as u64,
            actual: canonical.len() as u64,
        });
    }
    match PackLane::for_role(role) {
        PackLane::Ordinary => {
            if prefix.is_some() {
                return Err(StorageError::Integrity(
                    "ordinary lane representation has no prefix record",
                ));
            }
            let mut record = Vec::with_capacity(canonical.len() + 1);
            record.push(FULL_TAG);
            record.extend_from_slice(canonical);
            Ok(EncodedRecord {
                lane: PackLane::Ordinary,
                record,
                canonical_length: canonical.len(),
                raw_length: canonical.len(),
                base: None,
                depth: 0,
            })
        }
        PackLane::WholeFile | PackLane::Chunk => {
            let raw = raw_payload(canonical, role)?;
            let profile = match PackLane::for_role(role) {
                PackLane::WholeFile => CodecProfile::whole_file(capacities),
                _ => CodecProfile::chunk(),
            };
            if raw.is_empty() || raw.len() > profile.raw_limit() {
                return Err(StorageError::CapacityExceeded {
                    what: match PackLane::for_role(role) {
                        PackLane::WholeFile => "encoding.whole_file_raw",
                        _ => "encoding.chunk_raw",
                    },
                    limit: profile.raw_limit() as u64,
                    actual: raw.len() as u64,
                });
            }
            let base = prefix.map(|(id, _)| id);
            let frame = match prefix {
                // A PREFIX payload is never probed. Its frame is measured against
                // the base, not against the payload alone, and the selector that
                // asked for it already compares the two candidate records by width
                // - so the probe could only replace a decision that is made.
                Some((_, base_raw)) => workspace.compress_prefix(profile, raw, base_raw)?,
                None => {
                    let started = std::time::Instant::now();
                    let incompressible = workspace.payload_is_incompressible(profile, raw)?;
                    SaveProfile::charge(&mut profile_state.diag.probe_ns, started);
                    if incompressible {
                        // The codec found nothing in a bounded prefix of this
                        // payload, so the whole-payload scan would buy nothing.
                        // The payload is stored as it stands: the record carries
                        // the bytes themselves, so a wrong guess costs width and
                        // never correctness.
                        let (lane, record) =
                            plan_lane(role, raw.len(), None, raw, capacities, true)?;
                        return Ok(EncodedRecord {
                            lane,
                            record,
                            canonical_length: canonical.len(),
                            raw_length: raw.len(),
                            base: None,
                            depth: 0,
                        });
                    }
                    let frame = workspace.compress(profile, raw)?;
                    if frame.len() >= raw.len() {
                        // The codec ran and shrank nothing. The frame is released
                        // and the payload is stored at its own width: this costs
                        // no codec call at all and removes the case where a frame
                        // is stored larger than the bytes it describes.
                        let (lane, record) =
                            plan_lane(role, raw.len(), None, raw, capacities, true)?;
                        return Ok(EncodedRecord {
                            lane,
                            record,
                            canonical_length: canonical.len(),
                            raw_length: raw.len(),
                            base: None,
                            depth: 0,
                        });
                    }
                    frame
                }
            };
            let (lane, record) = plan_lane(role, raw.len(), base, &frame, capacities, false)?;
            Ok(EncodedRecord {
                lane,
                record,
                canonical_length: canonical.len(),
                raw_length: raw.len(),
                base,
                // Set by the selection, which knows the base's own.
                depth: 0,
            })
        }
        PackLane::Singleton => Err(StorageError::Integrity("singleton lane is planned")),
    }
}

/// Chooses the lane and frames `frame` in that lane's grammar.
///
/// The compact whole-file lane is preferred whenever the complete planned record
/// fits a normal pack; otherwise the record is planned into the singleton lane,
/// which is bounded by its own pack limit. The frame bytes are reused either way,
/// so the codec runs exactly once per representation.
fn plan_lane(
    role: ObjectRole,
    raw_length: usize,
    base: Option<ObjectId>,
    frame: &[u8],
    capacities: &StorageCapacities,
    stored: bool,
) -> StorageResult<(PackLane, Vec<u8>)> {
    // `stored` selects the record grammar and nothing else: a stored record is
    // FULL by construction (`encode_stored` refuses a base) and `base` is `None`
    // on every call that sets it.
    let build = |lane: PackLane| -> StorageResult<Vec<u8>> {
        if stored {
            record::encode_stored(lane, raw_length, frame)
        } else {
            record::encode(lane, raw_length, base, frame)
        }
    };
    let lane = PackLane::for_role(role);
    if lane != PackLane::WholeFile {
        return Ok((lane, build(lane)?));
    }
    let compact = build(PackLane::WholeFile)?;
    // A whole-file record lands in the compact lane only if a pack can hold a
    // group of it whole: the control area, the lane's **whole** reserved
    // directory region - which the format allocates whether or not the pack fills
    // it - and the group body, which is the compact record plus the record count
    // and one end offset. Sizing this against one directory entry instead would
    // admit a record that placement then refuses with
    // `CapacityExceeded { pack.assembled_length }`.
    let body = compact
        .len()
        .checked_add(8)
        .ok_or(StorageError::Integrity("compact group width"))?;
    let contribution = HEADER_LEN + directory_capacity(PackLane::WholeFile) + body;
    if contribution <= capacities.pack_limit {
        return Ok((PackLane::WholeFile, compact));
    }
    // The compact record lost. It is released before the singleton record is
    // built, so the two candidate records are never live together: at the largest
    // accepted record that overlap would be two ~16 MiB allocations for one
    // object, and only one of them is written.
    drop(compact);
    let record = build(PackLane::Singleton)?;
    let contribution = HEADER_LEN + DIRECTORY_ENTRY_LEN + record.len() + 8;
    if contribution > capacities.singleton_pack_limit {
        return Err(StorageError::CapacityExceeded {
            what: "encoding.singleton_pack",
            limit: capacities.singleton_pack_limit as u64,
            actual: contribution as u64,
        });
    }
    Ok((PackLane::Singleton, record))
}

/// Largest group body the owner accepts for one lane before placement decides.
pub fn lane_body_limit(lane: PackLane, capacities: &StorageCapacities) -> usize {
    match lane {
        PackLane::WholeFile => capacities.pack_limit,
        PackLane::Chunk => capacities.group_limit,
        PackLane::Ordinary => capacities.group_limit,
        PackLane::Singleton => capacities.singleton_pack_limit,
    }
}
