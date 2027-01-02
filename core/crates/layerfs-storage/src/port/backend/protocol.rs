//! `#525` `Prepare -> Publish -> Settle` recovery, duplicate-check fencing,
//! split-pack verification and read-only reclamation estimator types.

use super::super::PersistenceError;
use super::external::ExternalStoreId;
use crate::location::{ObjectLocation, PackInfo};
use crate::pack::layout;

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

/// Verifies that an object referencing an already-registered external pack
/// names a valid group inside the pack's persisted directory without issuing
/// any PUT or body GET (split-pack cross-batch registration).
///
/// Per-record counts live inside each group body and are verified on group decode.
pub fn verify_split_pack_record(
    info: PackInfo,
    persisted_directory: &[u8],
    object: &ObjectLocation,
) -> Result<(), PersistenceError> {
    super::external::validate_pack_bounds(info)?;
    if object.pack_id != info.pack_id {
        return Err(PersistenceError::Malformed);
    }
    let header = layout::parse_control_header(persisted_directory, info.length)
        .map_err(|_| PersistenceError::Malformed)?;
    if crate::location::PackDomain::for_lane(header.lane) != info.domain
        || header.body_offset != persisted_directory.len()
    {
        return Err(PersistenceError::Malformed);
    }
    let views = layout::directory_group_views(persisted_directory, header)
        .map_err(|_| PersistenceError::Malformed)?;
    views
        .get(object.group_number)
        .ok_or(PersistenceError::Malformed)?;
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
