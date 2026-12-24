//! Dynamic per-Workspace SQLite overlay page-cache budget calculation.
use layerfs_os::process::{MemoryInfo, MemoryPressure};

const NORMAL_BUDGET_MIN_KIB: u32 = 128 * 1024;
const NORMAL_BUDGET_MAX_KIB: u32 = 512 * 1024;
const FALLBACK_BUDGET_KIB: u32 = 256 * 1024;

const IDLE_KIB_NORMAL: u32 = 1024;
const IDLE_KIB_WARN: u32 = 512;
const IDLE_KIB_CRITICAL: u32 = 256;

/// Milliseconds of inactivity before a Workspace shrinks to idle cache size.
pub const IDLE_AFTER_NORMAL_MS: u64 = 4_000;
/// Milliseconds of inactivity before shrinking under `Warn` pressure.
pub const IDLE_AFTER_WARN_MS: u64 = 1_500;
/// Milliseconds of inactivity before shrinking under `Critical` pressure.
pub const IDLE_AFTER_CRITICAL_MS: u64 = 250;

const CRITICAL_PER_WORKSPACE_CAP_KIB: u32 = 8 * 1024;
const MAX_ACTIVITY_WEIGHT: u64 = 1024;

/// Activity snapshot for one live Workspace considered by [`compute_budgets`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MountActivity {
    pub namespace: i64,
    pub last_active_ms: u64,
    pub activity_work: u64,
    pub in_flight: bool,
}

/// Global budget parameters derived from host memory and pressure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RegimeBudget {
    pub pressure: MemoryPressure,
    pub total_budget_kib: u32,
    pub idle_kib: u32,
    pub idle_after_ms: u64,
    pub per_mount_cap_kib: u32,
    pub critical_release: bool,
}

/// Per-Workspace cache allocation result produced by [`compute_budgets`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BudgetPlan {
    pub regime: RegimeBudget,
    /// Target `pager_kib` per mount, indexed parallel to the input `mounts`.
    pub targets_kib: Vec<u32>,
    /// Earliest duration in milliseconds until an active mount becomes idle, if any.
    pub next_idle_check_ms: Option<u64>,
}

/// Derives global cache budget, idle floor and inactivity timeout from host
/// memory information and the configured per-Workspace ceiling.
pub fn regime_budget(ceiling_kib: u32, memory: Option<MemoryInfo>) -> RegimeBudget {
    let ceiling = ceiling_kib.max(1);
    let Some(info) = memory else {
        return RegimeBudget {
            pressure: MemoryPressure::Normal,
            total_budget_kib: FALLBACK_BUDGET_KIB,
            idle_kib: IDLE_KIB_NORMAL.min(ceiling),
            idle_after_ms: IDLE_AFTER_NORMAL_MS,
            per_mount_cap_kib: ceiling,
            critical_release: false,
        };
    };

    let total_kib = u32::try_from(info.total_bytes / 1024).unwrap_or(u32::MAX);
    let avail_kib = u32::try_from(info.available_bytes / 1024).unwrap_or(u32::MAX);
    let base_ram = if total_kib == 0 {
        FALLBACK_BUDGET_KIB
    } else {
        (total_kib / 32).clamp(NORMAL_BUDGET_MIN_KIB, NORMAL_BUDGET_MAX_KIB)
    };

    let (total_budget_kib, idle_kib, idle_after_ms, per_mount_cap_kib, critical_release) =
        match info.pressure {
            MemoryPressure::Normal => {
                let avail_cap = if avail_kib >= 64 * 1024 {
                    (avail_kib / 4).max(16 * 1024)
                } else {
                    (avail_kib / 4).max(1024)
                };
                (
                    base_ram.min(avail_cap),
                    IDLE_KIB_NORMAL,
                    IDLE_AFTER_NORMAL_MS,
                    ceiling,
                    false,
                )
            }
            MemoryPressure::Warn => {
                let avail_cap = if avail_kib >= 512 * 1024 {
                    (avail_kib / 8).max(64 * 1024)
                } else {
                    (avail_kib / 8).max(8 * 1024)
                };
                (
                    (base_ram / 2).min(avail_cap).max(4 * 1024),
                    IDLE_KIB_WARN,
                    IDLE_AFTER_WARN_MS,
                    ceiling,
                    false,
                )
            }
            MemoryPressure::Critical => {
                let avail_cap = (avail_kib / 16).max(4 * 1024);
                (
                    (base_ram / 8).min(avail_cap).max(1024),
                    IDLE_KIB_CRITICAL,
                    IDLE_AFTER_CRITICAL_MS,
                    ceiling.min(CRITICAL_PER_WORKSPACE_CAP_KIB),
                    true,
                )
            }
        };

    RegimeBudget {
        pressure: info.pressure,
        total_budget_kib: total_budget_kib.max(1),
        idle_kib: idle_kib.min(per_mount_cap_kib).max(1),
        idle_after_ms,
        per_mount_cap_kib: per_mount_cap_kib.max(1),
        critical_release,
    }
}

/// Computes target `pager_kib` for every mounted Workspace under `ceiling_kib`
/// and `memory`, keeping total cache bounded while prioritizing busy mounts.
pub fn compute_budgets(
    ceiling_kib: u32,
    memory: Option<MemoryInfo>,
    now_ms: u64,
    mounts: &[MountActivity],
) -> BudgetPlan {
    let mut regime = regime_budget(ceiling_kib, memory);
    let len = mounts.len();
    if len == 0 {
        return BudgetPlan {
            regime,
            targets_kib: Vec::new(),
            next_idle_check_ms: None,
        };
    }
    let count = u32::try_from(len).unwrap_or(u32::MAX);
    // Each connection needs at least 1 KiB, so the budget floor is mount count.
    regime.total_budget_kib = regime.total_budget_kib.max(count);

    let mut targets = vec![0u32; len];
    let per_slot_even = regime.total_budget_kib / count;
    let effective_idle = regime.idle_kib.min(per_slot_even).max(1);

    let mut busy_indices = Vec::new();
    let mut idle_used: u32 = 0;
    let mut next_idle_check_ms: Option<u64> = None;

    for (idx, m) in mounts.iter().enumerate() {
        let elapsed = now_ms.saturating_sub(m.last_active_ms);
        if m.in_flight || elapsed < regime.idle_after_ms {
            busy_indices.push(idx);
            if !m.in_flight {
                let remain = regime.idle_after_ms.saturating_sub(elapsed).max(1);
                next_idle_check_ms = Some(next_idle_check_ms.map_or(remain, |cur| cur.min(remain)));
            } else {
                next_idle_check_ms = Some(
                    next_idle_check_ms
                        .map_or(regime.idle_after_ms, |c| c.min(regime.idle_after_ms)),
                );
            }
        } else {
            targets[idx] = effective_idle;
            idle_used = idle_used.saturating_add(effective_idle);
        }
    }

    if busy_indices.is_empty() {
        return BudgetPlan {
            regime,
            targets_kib: targets,
            next_idle_check_ms: None,
        };
    }

    let mut remaining = regime.total_budget_kib.saturating_sub(idle_used);
    // Guarantee each busy mount at least its even idle-equivalent slice first
    // if total_budget permits, so busy mounts never fall below idle mounts.
    let min_busy = effective_idle.min(remaining / (busy_indices.len() as u32));
    if min_busy > 0 {
        for &idx in &busy_indices {
            targets[idx] = min_busy;
            remaining = remaining.saturating_sub(min_busy);
        }
    }

    // Weighted water-filling across uncapped busy mounts.
    let mut uncapped = busy_indices;
    while remaining > 0 && !uncapped.is_empty() {
        let mut total_weight: u64 = 0;
        for &idx in &uncapped {
            if targets[idx] < regime.per_mount_cap_kib {
                total_weight = total_weight.saturating_add(weight_for(&mounts[idx]));
            }
        }
        if total_weight == 0 {
            break;
        }

        let mut distributed_any = false;
        let snapshot_rem = remaining;
        let mut next_uncapped = Vec::with_capacity(uncapped.len());
        for &idx in &uncapped {
            let headroom = regime.per_mount_cap_kib.saturating_sub(targets[idx]);
            if headroom == 0 {
                continue;
            }
            let w = weight_for(&mounts[idx]);
            let raw_share =
                u32::try_from((u64::from(snapshot_rem) * w) / total_weight).unwrap_or(u32::MAX);
            let grant = raw_share.min(headroom).min(remaining);
            if grant > 0 {
                targets[idx] += grant;
                remaining -= grant;
                distributed_any = true;
            }
            if targets[idx] < regime.per_mount_cap_kib {
                next_uncapped.push(idx);
            }
        }

        if !distributed_any {
            // Integer rounding left `< total_weight` KiB: give 1 KiB each by highest activity.
            next_uncapped.sort_by(|&a, &b| {
                mounts[b]
                    .activity_work
                    .cmp(&mounts[a].activity_work)
                    .then_with(|| mounts[b].last_active_ms.cmp(&mounts[a].last_active_ms))
            });
            let mut handed_out = false;
            for &idx in &next_uncapped {
                if remaining == 0 {
                    break;
                }
                if targets[idx] < regime.per_mount_cap_kib {
                    targets[idx] += 1;
                    remaining -= 1;
                    handed_out = true;
                }
            }
            if !handed_out {
                break;
            }
        }
        uncapped = next_uncapped;
    }

    for target in &mut targets {
        *target = (*target).max(1);
    }

    BudgetPlan {
        regime,
        targets_kib: targets,
        next_idle_check_ms,
    }
}

fn weight_for(mount: &MountActivity) -> u64 {
    1 + mount.activity_work.min(MAX_ACTIVITY_WEIGHT)
}
