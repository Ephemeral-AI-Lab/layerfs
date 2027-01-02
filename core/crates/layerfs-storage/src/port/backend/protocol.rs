//! `#525` `Prepare -> Publish -> Settle` recovery, duplicate-check fencing,
//! split-pack verification and read-only reclamation estimator types.

use super::super::PersistenceError;
use super::external::ExternalStoreId;
use crate::encoding::codec::DecompressionWorkspace;
use crate::location::{ObjectLocation, PackDomain, PackInfo};
use crate::pack::{layout, repack};
use crate::policy;

/// Magic prefix identifying a canonical split-pack `record_index` header.
const RECORD_INDEX_MAGIC: [u8; 8] = *b"LFRECIX\0";
/// Format version of the canonical split-pack `record_index` binary encoding.
const RECORD_INDEX_VERSION: u32 = 1;
/// Fixed header width of a canonical split-pack `record_index` (in bytes):
/// `[magic 8][version 4][pack_id 8][lane_version 4][digest 32][length 4][group_count 4]`.
pub const RECORD_INDEX_HEADER_BYTES: usize = 64;

/// Catalog generation and optional external-store identity fenced inside every
/// mutating transaction so stale live, idle or open-tx sessions cannot publish.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CatalogFence {
    /// Monotonic incarnation bumped whenever catalog layout/compaction swaps.
    pub catalog_generation: u64,
    /// Bound external namespace identity, or `None` for inline-only catalogs.
    pub external_store_id: Option<ExternalStoreId>,
}

/// Durable state of one caller operation's bound commit attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AttemptState {
    /// Reserved before the commit could take effect; may still commit or abort.
    Bound,
    /// Atomically committed at `commit_seq`.
    Committed {
        /// Monotonic commit sequence number assigned inside the catalog tx.
        commit_seq: u64,
    },
    /// Definitively aborted and fenced against late delivery.
    Aborted,
}

/// Persisted `operation_id -> attempt_id` association enabling lost-reply
/// recovery without publishing a logical change twice.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AttemptBinding {
    /// Caller-chosen idempotency identifier.
    pub operation_id: [u8; 16],
    /// Unique catalog attempt token bound before head movement.
    pub attempt_id: [u8; 16],
    /// Canonical digest of the proposed content; reuse with a different digest
    /// must be rejected as `Malformed`.
    pub content_digest: [u8; 32],
    /// Target branch or stack label.
    pub target: String,
    /// Durable state recorded by the catalog.
    pub state: AttemptState,
}

/// Outcome of querying the catalog for a caller's `operation_id` after a lost
/// reply.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OperationLookup {
    /// Found the durable binding and its definitive state.
    Found(AttemptBinding),
    /// No binding exists (caller must still check whether an unfenced attempt
    /// could be in flight before deciding whether to submit a new attempt).
    NotFound,
    /// The binding record expired past retention; outcome remains `Unknown`
    /// unless independent evidence excludes both prior and late commits.
    Expired,
}

/// Duplicate-comparison status of a registration wave.
///
/// A wave `i` may register objects while an earlier wave `j < i` is still
/// `Checking`, but Branch head publication must wait until all `j <= i` reach
/// `Ready`; any `Failed` predecessor blocks head publication permanently.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DupCheckState {
    /// Byte/role comparison against an existing duplicate winner is pending.
    Checking,
    /// Verified compatible with winning objects (or no duplicates existed).
    Ready,
    /// Delayed byte or role mismatch detected; affected version must never
    /// become visible on any Branch head.
    Failed,
}

/// Evaluates whether a wave's Branch head publication may proceed given the
/// duplicate-check states of waves `<= target_wave` in wave order.
pub fn head_publish_allowed(
    predecessor_states: &[DupCheckState],
) -> Result<bool, PersistenceError> {
    if predecessor_states
        .iter()
        .any(|s| *s == DupCheckState::Failed)
    {
        return Err(PersistenceError::Malformed);
    }
    Ok(predecessor_states
        .iter()
        .all(|s| *s == DupCheckState::Ready))
}

/// Builds a canonical, pack-identity-bound `record_index` recording the exact
/// record count in every group of `body` (decoding compressed ordinary groups).
pub fn encode_pack_record_index(info: PackInfo, body: &[u8]) -> Result<Vec<u8>, PersistenceError> {
    let mut decomp = DecompressionWorkspace::new().map_err(|_| PersistenceError::Malformed)?;
    encode_pack_record_index_with_ws(info, body, &mut decomp)
}

pub(super) fn encode_pack_record_index_with_ws(
    info: PackInfo,
    body: &[u8],
    decomp: &mut DecompressionWorkspace,
) -> Result<Vec<u8>, PersistenceError> {
    super::external::validate_pack_bounds(info)?;
    if body.len() != info.length {
        return Err(PersistenceError::Malformed);
    }
    let header = layout::parse_header(body).map_err(|_| PersistenceError::Malformed)?;
    if PackDomain::for_lane(header.lane) != info.domain
        || layout::declared_length(body).map_err(|_| PersistenceError::Malformed)? != info.length
        || header.group_count > policy::GROUP_COUNT_LIMIT
    {
        return Err(PersistenceError::Malformed);
    }
    let counts = repack::record_counts(body, decomp).map_err(|_| PersistenceError::Malformed)?;
    if counts.len() != header.group_count {
        return Err(PersistenceError::Malformed);
    }
    let pack_len = u32::try_from(info.length).map_err(|_| PersistenceError::Malformed)?;
    let group_count = u32::try_from(counts.len()).map_err(|_| PersistenceError::Malformed)?;
    let total_bytes = RECORD_INDEX_HEADER_BYTES
        .checked_add(
            counts
                .len()
                .checked_mul(4)
                .ok_or(PersistenceError::Malformed)?,
        )
        .ok_or(PersistenceError::Malformed)?;
    let mut out = Vec::with_capacity(total_bytes);
    out.extend_from_slice(&RECORD_INDEX_MAGIC);
    out.extend_from_slice(&RECORD_INDEX_VERSION.to_le_bytes());
    out.extend_from_slice(&info.pack_id.to_le_bytes());
    out.extend_from_slice(&header.lane.version().to_le_bytes());
    out.extend_from_slice(info.key.as_bytes());
    out.extend_from_slice(&pack_len.to_le_bytes());
    out.extend_from_slice(&group_count.to_le_bytes());
    for count in counts {
        if !(1..=policy::RECORD_COUNT_LIMIT).contains(&count) {
            return Err(PersistenceError::Malformed);
        }
        let encoded = u32::try_from(count).map_err(|_| PersistenceError::Malformed)?;
        out.extend_from_slice(&encoded.to_le_bytes());
    }
    Ok(out)
}

fn decode_record_index(
    info: PackInfo,
    persisted_directory: &[u8],
    persisted_record_index: &[u8],
) -> Result<Vec<u32>, PersistenceError> {
    super::external::validate_pack_bounds(info)?;
    let header = layout::parse_control_header(persisted_directory, info.length)
        .map_err(|_| PersistenceError::Malformed)?;
    if PackDomain::for_lane(header.lane) != info.domain
        || header.body_offset != persisted_directory.len()
        || header.group_count > policy::GROUP_COUNT_LIMIT
    {
        return Err(PersistenceError::Malformed);
    }
    layout::directory_group_views(persisted_directory, header)
        .map_err(|_| PersistenceError::Malformed)?;
    let expected_len = RECORD_INDEX_HEADER_BYTES
        .checked_add(
            header
                .group_count
                .checked_mul(4)
                .ok_or(PersistenceError::Malformed)?,
        )
        .ok_or(PersistenceError::Malformed)?;
    if persisted_record_index.len() != expected_len
        || persisted_record_index[0..8] != RECORD_INDEX_MAGIC
    {
        return Err(PersistenceError::Malformed);
    }
    let version = u32::from_le_bytes(
        persisted_record_index[8..12]
            .try_into()
            .map_err(|_| PersistenceError::Malformed)?,
    );
    let pack_id = i64::from_le_bytes(
        persisted_record_index[12..20]
            .try_into()
            .map_err(|_| PersistenceError::Malformed)?,
    );
    let lane_version = u32::from_le_bytes(
        persisted_record_index[20..24]
            .try_into()
            .map_err(|_| PersistenceError::Malformed)?,
    );
    let pack_len = u32::from_le_bytes(
        persisted_record_index[56..60]
            .try_into()
            .map_err(|_| PersistenceError::Malformed)?,
    );
    let group_count = u32::from_le_bytes(
        persisted_record_index[60..64]
            .try_into()
            .map_err(|_| PersistenceError::Malformed)?,
    );
    if version != RECORD_INDEX_VERSION
        || pack_id != info.pack_id
        || lane_version != header.lane.version()
        || &persisted_record_index[24..56] != info.key.as_bytes().as_slice()
        || pack_len as usize != info.length
        || group_count as usize != header.group_count
    {
        return Err(PersistenceError::Malformed);
    }
    let mut counts = Vec::with_capacity(header.group_count);
    for chunk in persisted_record_index[RECORD_INDEX_HEADER_BYTES..].chunks_exact(4) {
        let count = u32::from_le_bytes(chunk.try_into().map_err(|_| PersistenceError::Malformed)?);
        if !(1..=policy::RECORD_COUNT_LIMIT).contains(&(count as usize)) {
            return Err(PersistenceError::Malformed);
        }
        counts.push(count);
    }
    Ok(counts)
}

/// Validates that `persisted_record_index` matches `info` and `persisted_directory`.
pub fn verify_pack_record_index(
    info: PackInfo,
    persisted_directory: &[u8],
    persisted_record_index: &[u8],
) -> Result<(), PersistenceError> {
    let _ = decode_record_index(info, persisted_directory, persisted_record_index)?;
    Ok(())
}

/// Verifies that `object` names a valid `(pack_id, group_number, record_number)`
/// inside a pack using its persisted directory and pack-identity-bound
/// `record_index`, issuing zero PUTs and zero body GETs.
pub fn verify_split_pack_record(
    info: PackInfo,
    persisted_directory: &[u8],
    persisted_record_index: &[u8],
    object: &ObjectLocation,
) -> Result<(), PersistenceError> {
    let counts = decode_record_index(info, persisted_directory, persisted_record_index)?;
    if object.pack_id != info.pack_id
        || object.canonical_length == 0
        || object.canonical_length > policy::CANONICAL_LIMIT
        || PackDomain::for_lane(layout::PackLane::for_role(object.role)) != info.domain
    {
        return Err(PersistenceError::Malformed);
    }
    let record_count = *counts
        .get(object.group_number)
        .ok_or(PersistenceError::Malformed)? as usize;
    if object.record_number >= record_count {
        return Err(PersistenceError::Malformed);
    }
    Ok(())
}

/// Read-only whole-pack vs partially-live waste estimate bound to one
/// observation point and denominator (`total_external_bytes`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WholePackReclamationEstimate {
    /// Total bytes across all external packs tracked by the catalog.
    pub total_external_bytes: u64,
    /// Bytes inside wholly unused packs with zero live, delta-base, pending,
    /// reader, snapshot or backup-horizon references (reclaimable without repack).
    pub whole_pack_reclaimable_bytes: u64,
    /// Count of wholly unused reclaimable packs.
    pub whole_pack_reclaimable_packs: u64,
    /// Dead raw-group bytes inside partially live packs (requires repacking).
    pub partial_pack_dead_raw_bytes: u64,
    /// Count of partially live packs containing compressed groups whose exact
    /// dead bytes are unattributed without decoding.
    pub partial_pack_unattributed_compressed_packs: u64,
    /// Bytes held solely because an object serves as a delta base.
    pub delta_base_only_bytes: u64,
    /// Bytes whose reclamation eligibility the catalog cannot prove.
    pub unconfirmed_bytes: u64,
}

impl WholePackReclamationEstimate {
    /// Fraction of `total_external_bytes` eligible for whole-pack removal
    /// without repacking, or `None` when `total_external_bytes == 0`.
    pub fn whole_pack_ratio(&self) -> Option<f64> {
        (self.total_external_bytes > 0)
            .then_some(self.whole_pack_reclaimable_bytes as f64 / self.total_external_bytes as f64)
    }

    /// Fraction of `total_external_bytes` accounted as raw dead bytes inside
    /// partially live packs, or `None` when `total_external_bytes == 0`.
    pub fn partial_waste_ratio(&self) -> Option<f64> {
        (self.total_external_bytes > 0)
            .then_some(self.partial_pack_dead_raw_bytes as f64 / self.total_external_bytes as f64)
    }
}
