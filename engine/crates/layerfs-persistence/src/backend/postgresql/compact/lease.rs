//! #389 stage G: lease-based online GC policy, orphan pack grace period, and
//! Snapshot Rule verification helpers.
//!
//! Under stages C鈥揋, writers may commit pack bodies and register content-addressed
//! objects outside any Store-wide lock. To allow GC/compaction to reclaim junk and
//! orphans on a busy Store without requiring zero mounts:
//! 1. Each active writer/mount lease records a base snapshot (`base_pack_id`,
//!    `expires_ms`).
//! 2. Snapshot Rule: a writer may reuse an existing object (dedup hit or delta
//!    base) only if it is reachable from its lease's starting snapshot or written
//!    in its own session.
//! 3. Orphan Grace Period: unreferenced packs with `pack_id > grace_pack_cutoff`
//!    (or younger than `grace_period_ms`) are preserved; older unreferenced orphan
//!    packs are reclaimed.

/// Default orphan pack grace period (5 minutes), exceeding any in-flight Commit.
pub const DEFAULT_ORPHAN_GRACE_MS: u64 = 300_000;

/// Policy governing lease-based online GC and orphan pack reclamation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LeaseGcPolicy {
    /// Minimum age (in milliseconds) before an unreferenced orphan pack may be
    /// reclaimed by compaction.
    pub orphan_grace_ms: u64,
    /// When true, compaction unions active unexpired mount lease horizons into
    /// its mark set rather than requiring zero live mounts.
    pub allow_live_leases: bool,
}

impl Default for LeaseGcPolicy {
    fn default() -> Self {
        let orphan_grace_ms = std::env::var("LAYERFS_PG_GC_ORPHAN_GRACE_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(DEFAULT_ORPHAN_GRACE_MS);
        let allow_live_leases = std::env::var("LAYERFS_PG_GC_LEASE_MODE")
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
        Self {
            orphan_grace_ms,
            allow_live_leases,
        }
    }
}

/// Snapshot Rule check for stages D鈥揋: determines whether a writer holding a
/// lease starting at `lease_base_pack_id` may reuse an existing object located
/// in `object_pack_id` (or written in its own session).
#[inline]
pub const fn may_reuse_object(
    lease_base_pack_id: i64,
    object_pack_id: i64,
    written_in_own_session: bool,
) -> bool {
    written_in_own_session || object_pack_id <= lease_base_pack_id
}

/// Orphan pack reclamation decision under `grace_cutoff_pack_id`:
/// - Any pack referenced by a live `object_location` is NEVER reclaimed.
/// - An unreferenced orphan pack is reclaimed only if `pack_id <= grace_cutoff_pack_id`
///   and `pack_age_ms >= policy.orphan_grace_ms`.
#[inline]
pub const fn may_reclaim_orphan_pack(
    policy: LeaseGcPolicy,
    referenced_by_live_locator: bool,
    pack_id: i64,
    grace_cutoff_pack_id: i64,
    pack_age_ms: u64,
) -> bool {
    !referenced_by_live_locator
        && pack_id <= grace_cutoff_pack_id
        && pack_age_ms >= policy.orphan_grace_ms
}
