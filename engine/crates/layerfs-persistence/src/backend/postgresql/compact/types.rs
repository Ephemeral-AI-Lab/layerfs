//! §8 compaction types and constants: the dead totals, the op row and the built/swapped run.

use layerfs_history::error::HistoryError;

/// A PostgreSQL compaction failure, including the known result of a round
/// whose final intent release refused or did not answer.
#[derive(Debug, Eq, PartialEq)]
pub enum PostgresCompactError {
    /// A failure before the final intent release.
    History(HistoryError),
    /// The mark-only result or rebuild is settled, but release did not succeed.
    Release {
        /// The settled round's operation ID.
        op_id: [u8; 16],
        /// The installed Store generation, unchanged on the mark-only path.
        generation: u64,
        /// The original release failure.
        error: HistoryError,
    },
}

impl PostgresCompactError {
    pub(crate) fn history(&self) -> &HistoryError {
        match self {
            Self::History(error) | Self::Release { error, .. } => error,
        }
    }

    pub(crate) fn into_history(self) -> HistoryError {
        match self {
            Self::History(error) | Self::Release { error, .. } => error,
        }
    }
}

impl From<HistoryError> for PostgresCompactError {
    fn from(error: HistoryError) -> Self {
        Self::History(error)
    }
}

impl std::fmt::Display for PostgresCompactError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::History(error) => error.fmt(f),
            Self::Release { op_id, generation, error } => write!(
                f, "compaction {} settled at generation {generation}, but intent release did not finish: {error}",
                super::op::hex(op_id)
            ),
        }
    }
}

impl std::error::Error for PostgresCompactError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.history())
    }
}

/// The §3 rebuild threshold: rebuild when dead * 10 >= stored.
pub(crate) const THRESHOLD: u64 = 10;

/// `lfs_gc_<hex>`: the deterministic scratch schema name.
pub(crate) const SCRATCH_PREFIX: &str = "lfs_gc_";

/// §3: rebuild when the dead bytes the mark measured are at least a tenth of
/// the stored bytes the same mark read. Both totals come from the mark
/// snapshot: a live `pack` total read after the mark is not its denominator,
/// because a publication in between would flip a `none` decision to `rebuild`.
pub fn takes_rebuild_path(stored_at_mark: i64, live_stored: i64) -> bool {
    let stored = u64::try_from(stored_at_mark).unwrap_or(0);
    let live = u64::try_from(live_stored).unwrap_or(0);
    stored > 0 && stored.saturating_sub(live).saturating_mul(THRESHOLD) >= stored
}

/// The three wholly dead domains the swap records before COMMIT.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct DeadTotals {
    pub(crate) canonical: i64,
    pub(crate) stored: i64,
    pub(crate) metadata: i64,
    pub(crate) logical: i64,
}

/// One compaction op row, as the next call judges it.
#[derive(Clone, Debug)]
pub(crate) struct OpRow {
    pub(crate) op_id: Option<[u8; 16]>,
    pub(crate) generation: i64,
    pub(crate) phase: String,
    pub(crate) artifact: Option<String>,
    pub(crate) dead: DeadTotals,
    pub(crate) totals_applied: bool,
    pub(crate) pid: Option<i64>,
    pub(crate) backend_start: Option<String>,
    /// The login role of the recorded backend, so the lost-COMMIT recovery
    /// can match (pid, backend_start, usename, datname) exactly instead of by
    /// pid alone.
    pub(crate) usename: Option<String>,
    /// `pg_total_relation_size(pack,object_location)` before the swap, so a
    /// resumed `G + 1` report can still answer `physicalShrink`.
    pub(crate) physical_before: u64,
    /// The same measurement after the swap, taken inside the swap transaction
    /// so a later save (AC-28) cannot inflate the resumed report's shrink.
    pub(crate) physical_after: u64,
    /// The scratch schema's extent at the end of Phase A, the run's peak temp.
    pub(crate) peak_temp: u64,
    /// The mark's kept-waste accounting, for a resumed `G + 1` report.
    pub(crate) kept_waste: crate::gc::compact::CompactKeptWaste,
    /// `store_totals.stored` at the mark, for the resumed report's zero reasons.
    pub(crate) total_stored: i64,
}

/// What Phase A leaves for Phase B.
pub(crate) struct Built {
    pub(crate) scratch: String,
    /// The run's peak temp: the scratch relations plus the WAL they wrote,
    /// sampled after every copy batch (never the post-build final size alone).
    pub(crate) peak_temp: u64,
    pub(crate) dead: DeadTotals,
}

/// What the swap records for the report and Phase C.
pub(crate) struct Swapped {
    pub(crate) physical_before: u64,
    pub(crate) physical_after: u64,
    pub(crate) peak_temp: u64,
    pub(crate) dead: DeadTotals,
}
