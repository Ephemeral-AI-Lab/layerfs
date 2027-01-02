//! Monotonic plugin cursors, gap-free `xid8` high-watermarks, cycle-checked
//! `O(1)` virtual branch forks, and explicit read barriers.

use crate::plugin::taxonomy::PluginError;
use layerfs_storage::port::{ExternalStoreId, PersistenceError};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

/// Monotonic replication cursor bound to one catalog and external store namespace.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PluginCursor {
    /// Authoritative catalog identifier.
    pub catalog_id: [u8; 32],
    /// Optional bound external store identifier (`None` for inline-only catalogs).
    pub external_store_id: Option<ExternalStoreId>,
    /// Monotonic catalog generation bumped across compactions/swaps.
    pub catalog_generation: u64,
    /// Last contiguous committed catalog sequence applied by the plugin.
    pub commit_seq: u64,
}

impl PluginCursor {
    /// Validates namespace/generation invariants and advances monotonically.
    /// Returns `Ok(true)` if either generation or `commit_seq` moved forward.
    pub fn validate_and_advance(&mut self, incoming: &Self) -> Result<bool, PluginError> {
        if self.catalog_id != incoming.catalog_id
            || self.external_store_id != incoming.external_store_id
        {
            return Err(PluginError::FenceMismatch(
                "plugin cursor catalog_id or external_store_id mismatch".to_owned(),
            ));
        }
        if incoming.catalog_generation < self.catalog_generation
            || (incoming.catalog_generation == self.catalog_generation
                && incoming.commit_seq < self.commit_seq)
        {
            return Err(PluginError::FenceMismatch(
                "plugin cursor regression refused".to_owned(),
            ));
        }
        let advanced = incoming.commit_seq > self.commit_seq
            || incoming.catalog_generation > self.catalog_generation;
        self.catalog_generation = incoming.catalog_generation;
        self.commit_seq = incoming.commit_seq;
        Ok(advanced)
    }
}

/// Computes the contiguous high-watermark for concurrent PostgreSQL commits:
/// sorts by `(commit_seq ASC, tx_xid DESC)` so if duplicate `commit_seq` rows
/// contain an in-flight `tx_xid >= snapshot_xmin`, iteration stops before
/// advancing past that sequence.
pub fn contiguous_hwm(entries: &[(u64, u64)], snapshot_xmin: u64) -> u64 {
    let mut ordered: Vec<(u64, u64)> = entries.to_vec();
    ordered.sort_by(|&(ax, aseq), &(bx, bseq)| aseq.cmp(&bseq).then_with(|| bx.cmp(&ax)));
    let mut hwm = 0u64;
    for (tx_xid, commit_seq) in ordered {
        if tx_xid >= snapshot_xmin {
            break;
        }
        hwm = commit_seq;
    }
    hwm
}

/// Tracks `O(1)` virtual branch forks with cycle detection and bounded depth.
#[derive(Clone, Debug, Default)]
pub struct BranchForkMap {
    /// Maps `branch_id -> (parent_branch_id, fork_seq)`.
    forks: BTreeMap<String, (String, u64)>,
}

impl BranchForkMap {
    /// Records `new_branch` forked from `source_branch` at `fork_seq`, rejecting
    /// empty names, self-forks, and cycles.
    pub fn record_fork(
        &mut self,
        new_branch: &str,
        source_branch: &str,
        fork_seq: u64,
    ) -> Result<(), PersistenceError> {
        if new_branch.is_empty() || source_branch.is_empty() || new_branch == source_branch {
            return Err(PersistenceError::Malformed);
        }
        // Walk ancestors from `source_branch` to reject introducing a cycle.
        let mut cur = source_branch;
        let mut seen = BTreeSet::new();
        let mut reached_root = false;
        for _ in 0..1024 {
            if cur == new_branch {
                return Err(PersistenceError::Malformed);
            }
            if !seen.insert(cur) {
                return Err(PersistenceError::Malformed);
            }
            match self.forks.get(cur) {
                Some((parent, _)) => cur = parent.as_str(),
                None => {
                    reached_root = true;
                    break;
                }
            }
        }
        if !reached_root {
            return Err(PersistenceError::Refused {
                status: "branch fork lineage exceeds 1024 hops".to_owned(),
            });
        }
        self.forks
            .insert(new_branch.to_owned(), (source_branch.to_owned(), fork_seq));
        Ok(())
    }

    /// Returns the lineage chain `[(branch_id, max_visible_seq)]` from the
    /// queried branch up to its root ancestor (rejecting cycles or depth > 1024).
    pub fn lineage(
        &self,
        branch: &str,
        head_seq: u64,
    ) -> Result<Vec<(String, u64)>, PersistenceError> {
        if branch.is_empty() {
            return Err(PersistenceError::Malformed);
        }
        let mut chain = Vec::new();
        let mut seen = BTreeSet::new();
        let mut cur = branch.to_owned();
        let mut ceiling = head_seq;
        for _ in 0..1024 {
            if !seen.insert(cur.clone()) {
                return Err(PersistenceError::Malformed);
            }
            chain.push((cur.clone(), ceiling));
            match self.forks.get(&cur) {
                Some((parent, fork_seq)) => {
                    ceiling = ceiling.min(*fork_seq);
                    cur = parent.clone();
                }
                None => return Ok(chain),
            }
        }
        Err(PersistenceError::Refused {
            status: "branch fork lineage exceeds 1024 hops".to_owned(),
        })
    }
}

/// Query consistency barrier requested by callers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReadBarrier {
    /// Serve immediately if lag is within `max_lag_seqs`; otherwise `Lagging`.
    BestEffortBoundedStale {
        /// Maximum allowed gap behind `head_seq`.
        max_lag_seqs: u64,
    },
    /// Readiness-wait up to `budget` for `applied_seq >= target_seq`.
    WaitForCommitSeq {
        /// Minimum commit sequence required by the reader.
        target_seq: u64,
        /// Explicit wait budget before returning `Lagging`.
        budget: Duration,
    },
}

/// Checks a read barrier without stalling silently or overshooting `budget`.
pub fn check_barrier(
    barrier: ReadBarrier,
    head_seq: u64,
    mut current_seq: impl FnMut() -> u64,
) -> Result<u64, PluginError> {
    match barrier {
        ReadBarrier::BestEffortBoundedStale { max_lag_seqs } => {
            let cur = current_seq();
            if head_seq.saturating_sub(cur) > max_lag_seqs {
                return Err(PluginError::Lagging {
                    current_seq: cur,
                    target_seq: head_seq.saturating_sub(max_lag_seqs),
                });
            }
            Ok(cur)
        }
        ReadBarrier::WaitForCommitSeq { target_seq, budget } => {
            let start = Instant::now();
            loop {
                let cur = current_seq();
                if cur >= target_seq {
                    return Ok(cur);
                }
                let elapsed = start.elapsed();
                if elapsed >= budget {
                    return Err(PluginError::Lagging {
                        current_seq: cur,
                        target_seq,
                    });
                }
                let wait = budget.saturating_sub(elapsed).min(Duration::from_millis(2));
                std::thread::park_timeout(wait);
            }
        }
    }
}

/// Checks whether a catalog outbox cursor expired past retained history.
pub fn check_cursor_retention(oldest_seq: u64, requested_seq: u64) -> Result<(), PluginError> {
    if oldest_seq > 0 && requested_seq < oldest_seq {
        return Err(PluginError::CursorExpired {
            oldest_seq,
            requested_seq,
        });
    }
    Ok(())
}
