//! The `store.compact` request and §11 receipt both backends share, the
//! compaction phase lists and the `store.status` compaction projection.
//!
//! The §11 report itself is [`CompactReceipt`]: both backends return that one
//! type and the control layer renders it with one serializer. §11 names are
//! logical; the rendered keys are snake_case (§10).
use crate::KeptWaste;
use layerfs_content::ObjectId;
use std::path::Path;

/// Progress phases of a SQLite compaction, in order. Progress events, elapsed
/// metrics and `CompactStatus::phases` still report them, and a legacy record's
/// phase reads back from this set; a new run's `.compact-op` instead keeps the
/// invariant `phase=compact`, which external readers see as coarse `mark`.
pub const SQLITE_COMPACT_PHASES: [&str; 5] = ["mark", "build", "verify", "install", "cleanup"];

/// The PostgreSQL §8 compaction phases, in order: Phase M mark, Phase A
/// build, Phase B swap and Phase C cleanup. These are the values a
/// PostgreSQL `gc_op` row records, distinct from the SQLite §7 phases.
pub const POSTGRES_COMPACT_PHASES: [&str; 4] = ["mark", "build", "swap", "cleanup"];

/// The operation `store.status` shows while a compaction runs, or after a dead
/// owner left one (§11): `mark`, `build`, `verify` or `install`.
///
/// It is read from `<store>.compact-op` alone; the Store database, its
/// artifacts and the directory listing are never opened for it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompactStatus {
    /// The operation identity as `op-<hex>`.
    pub id: String,
    /// The call that owns it: `store.compact`.
    pub name: &'static str,
    /// The reported phase: coarse `mark` for a run that saves no step, or a
    /// legacy record's recorded phase.
    pub phase: String,
    /// When the run started, in Unix milliseconds.
    pub started: i64,
    /// Whether the outcome is unknown: a settled run removes its record.
    pub uncertain: bool,
    /// `busy` while the owner lives, `unresolved` once it is gone.
    pub state: &'static str,
    /// The backend's phases, in order, for a progress view.
    pub phases: &'static [&'static str],
}

/// §3 uses one mark's totals. Each backend supplies the waste it can reclaim.
pub fn rebuild_pays(stored: u64, dead: u64) -> bool {
    stored > 0 && dead.saturating_mul(10) >= stored
}

/// Which §3 path a compaction took.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompactPath {
    /// Below the 10% dead-bytes threshold (wholly dead packs plus the dead
    /// records the mark found inside retained packs): mark only, nothing
    /// written.
    None,
    /// A rebuild installed at `G → G+1`.
    Rebuild,
}

impl CompactPath {
    /// The report's `path` text.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Rebuild => "rebuild",
        }
    }
}

/// A test-only stop point of the run, so a crash between phases can be
/// exercised. The run leaves the state a crash would leave and reports an
/// unknown outcome; the next `store.compact` must recover it (§9).
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompactFailpoint {
    /// Before the seal, while the open session, the writer lane and the
    /// admission intent are still held.
    BeforeSeal,
    /// After the seal returns and before the sealed file is read back.
    BeforeSealRead,
    /// After the seal and the sealed-state comparison, before any artifact.
    AfterSeal,
    /// Inside the build, before the visited scratch or the copy is written.
    BeforeCopy,
    /// Inside the build, immediately before the fresh file's first write.
    /// The fresh file does not exist yet; the real-kill arm stops here with
    /// the visited scratch present and no staged name on disk. The in-process
    /// `DuringCopy` arm keeps the torn-target state.
    BeforeLoad,
    /// Inside the build, after the fresh file's schema is created and before
    /// the retained rows are copied: the state a crash inside the bulk load
    /// leaves.
    DuringCopy,
    /// After the fresh staged file is built, indexed and switched to WAL.
    AfterBuild,
    /// The fresh Store's first write meets a bounded filesystem (ENOSPC).
    CapacityAtBuild,
    /// After the staged file is switched to WAL and checkpointed.
    AfterWalSwitch,
    /// Inside the verification, after the schema and row-count checks.
    DuringVerify,
    /// After the immutable verification passes.
    AfterVerify,
    /// Immediately before the rename would run.
    BeforeInstall,
    /// After the rename and before the directory fsync (rename/journal).
    DuringRename,
    /// After the rename and directory fsync.
    AfterInstall,
    /// Inside the settle, after the artifact set is removed and before the op
    /// record.
    DuringSettle,
    /// PostgreSQL: after Phase M wrote the op and the dead set, before Phase A.
    PostgresAfterMark,
    /// PostgreSQL: after Phase A built and verified the scratch tables.
    PostgresAfterBuild,
    /// PostgreSQL: after Phase B committed the swap, before Phase C.
    PostgresAfterSwap,
    /// PostgreSQL: after Phase C settled the op.
    PostgresAfterCleanup,
    /// Not a crash: the run's own `stop` flag is set where `BeforeSeal`
    /// stops, after the mark is committed and before the seal, so the
    /// cooperative stop there (D5) is exercised.
    StopBeforeSeal,
}

/// Reports whether a recorded owner is provably a live process of the
/// caller's kernel: `(pid, kernel start time, boot id, PID namespace)`. The
/// caller's platform process facts answer it, because the engine layer holds
/// no process table.
pub type OwnerLiveness = fn(Option<u32>, Option<u64>, Option<u128>, Option<u64>) -> bool;

/// Inputs one `store.compact` attempt uses.
#[derive(Clone, Debug, Default)]
pub struct CompactRequest {
    /// 16-byte operation identity, written as the admission intent's `op_id`.
    pub op_id: [u8; 16],
    /// Owning runtime token, for the op and intent records.
    pub owner_runtime: Option<String>,
    /// Owning boot token, for the op and intent records.
    pub owner_boot: Option<String>,
    /// The owning process id, so `store.status` can tell a live run from a
    /// leftover (§11). The kernel start time and boot id, when known, keep a
    /// reused id from passing as the owner.
    pub owner_pid: Option<u32>,
    /// The owner's kernel start time (the lease's second field).
    pub owner_pid_start: Option<u64>,
    /// The owner's kernel boot id (the lease's third field).
    pub owner_pid_boot: Option<u128>,
    /// Process evidence for legacy records. For new SQLite records the
    /// engine checks the marker lock even when a caller supplies no PID.
    pub owner_live: Option<OwnerLiveness>,
    /// A test-only stop point; production callers leave it `None`.
    pub failpoint: Option<CompactFailpoint>,
    /// A test-only hook called after verification and immediately before the
    /// §10 install fence, so a test can replace the Store under the sealed
    /// handle. Production callers leave it `None`.
    #[doc(hidden)]
    pub before_install_hook: Option<fn(&Path)>,
    /// A test-only hook called after the writer lane is released and
    /// immediately before the §9 settle, so a test can run a second compaction
    /// in the window where the first run no longer holds the lane. Production
    /// callers leave it `None`.
    #[doc(hidden)]
    pub before_settle_hook: Option<fn(&Path)>,
    /// Per-call cooperative stop flag checked between phases and batches.
    pub stop: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

impl CompactRequest {
    /// Returns true when the caller asked this compaction to stop.
    pub fn stopped(&self) -> bool {
        self.stop
            .as_ref()
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
    }
}

/// The report keeps at most this many kept-waste delta-base identities (§11,
/// S7): a rebuild of a Store with millions of bases must not serialise a
/// multi-megabyte reference list into its receipt. The bytes still count the
/// whole kept set.
pub const DELTA_BASE_REFERENCES_CAP: usize = 1024;

/// The `keptWaste` §11 part of a compaction report.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CompactKeptWaste {
    /// Bytes of unreferenced records inside packs the mark retained.
    pub dead_in_retained_packs_bytes: u64,
    /// Bytes of objects reached only as a delta base.
    pub delta_bases_bytes: u64,
    /// The objects counted by [`Self::delta_bases_bytes`], in ascending order,
    /// capped at [`DELTA_BASE_REFERENCES_CAP`] entries.
    pub delta_base_references: Vec<[u8; 32]>,
    /// Whether [`Self::delta_base_references`] was cut at the cap; the wire
    /// renders a capped list as `{value, cap}` (S7).
    pub delta_base_references_capped: bool,
    /// Bytes of `inode_value_block` rows, which 2.0 keeps in full.
    pub inode_blocks_bytes: u64,
}

impl CompactKeptWaste {
    /// One mark's kept-waste accounting, capped at
    /// [`DELTA_BASE_REFERENCES_CAP`] identities. Both backends project their
    /// receipt through this constructor so the cap cannot drift.
    pub fn from_waste(waste: &KeptWaste) -> Self {
        let (references, cut) = cap_delta_references(waste.delta_base_references());
        Self {
            dead_in_retained_packs_bytes: waste.dead_in_retained_packs_bytes(),
            delta_bases_bytes: waste.delta_bases_bytes(),
            delta_base_references: references,
            // The mark already bounded its own list, so its recorded cut is the
            // authority; `cut` covers a cap that ever becomes tighter than the
            // mark's bound.
            delta_base_references_capped: waste.delta_base_references_capped() || cut,
            inode_blocks_bytes: waste.inode_blocks_bytes(),
        }
    }

    /// Whether every part is zero.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.dead_in_retained_packs_bytes == 0
            && self.delta_bases_bytes == 0
            && self.inode_blocks_bytes == 0
    }
}

/// The report's `deltaBases.references`: the first [`DELTA_BASE_REFERENCES_CAP`]
/// identities in ascending order, and whether the list was cut.
pub fn cap_delta_references(ids: &[ObjectId]) -> (Vec<[u8; 32]>, bool) {
    (
        ids.iter()
            .take(DELTA_BASE_REFERENCES_CAP)
            .map(|id| *id.as_bytes())
            .collect(),
        ids.len() > DELTA_BASE_REFERENCES_CAP,
    )
}

/// The `residue` §11 part of a compaction report.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CompactResidue {
    /// Bytes left behind by the artifact set after settle.
    pub bytes: u64,
    /// The artifact file names that remain.
    pub artifacts: Vec<String>,
    /// Why anything remains, when it does.
    pub reason: Option<String>,
}

/// One zero report field and its §11 `zeroReason`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CompactZeroReason {
    /// The report field the reason explains.
    pub field: &'static str,
    /// One word of the §11 vocabulary. The #711 report-semantics fix adds
    /// `no-free-pages` (a rebuild whose source Store had no reusable pages) and
    /// `no-shrink` (a rebuild with dead bytes but no physical file delta).
    pub reason: &'static str,
}

impl CompactZeroReason {
    /// The §10 wire key this reason names: the §11 logical name rendered
    /// snake_case, the same mapping the report serializer uses.
    #[must_use]
    pub fn wire_field(self) -> &'static str {
        match self.field {
            "deadBytesBound" => "dead_bytes_bound",
            "deadBytesRefined" => "dead_bytes_refined",
            "logicalDiscarded" => "logical_discarded",
            "backendReusable" => "backend_reusable",
            "physicalShrink" => "physical_shrink",
            "keptWaste" => "kept_waste",
            "peakTempBytes" => "peak_temp_bytes",
            other => other,
        }
    }
}

/// The §11 report `store.compact` returns.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompactReceipt {
    /// `none` or `rebuild`.
    pub path: CompactPath,
    /// The generation the mark ran at.
    pub generation_before: u64,
    /// The installed generation: equal on `none`.
    pub generation_after: u64,
    /// Bytes in wholly dead packs after the metadata walk; the path's input.
    pub dead_bytes_bound: u64,
    /// The same bytes after the payload sweep (§7 step 4). The mark resolves the
    /// whole retained set and no second sweep runs, so this equals
    /// `dead_bytes_bound` on every path (#42 A10).
    pub dead_bytes_refined: u64,
    /// The canonical bytes of the collected objects, deduplicated by object
    /// id (#42 A8).
    pub logical_discarded: u64,
    /// The source Store's pre-mark free pages × page size on a rebuild; the
    /// live Store's count on `none` (#42 A8).
    pub backend_reusable: u64,
    /// Old file size minus new.
    pub physical_shrink: u64,
    /// The bytes the mark keeps that no retained root needs.
    pub kept_waste: CompactKeptWaste,
    /// Peak temporary bytes the run needed.
    pub peak_temp_bytes: u64,
    /// The artifact set left after settle; empty on success.
    pub residue: CompactResidue,
    /// §13: the report is an estimate, not a measurement.
    pub estimate: bool,
    /// One `zeroReason` per zero report field.
    pub zero_reasons: Vec<CompactZeroReason>,
}

/// Measured inputs for a new or resumed §11 receipt.
pub struct ReceiptFacts {
    /// Mark only or rebuild.
    pub path: CompactPath,
    /// Generation at the mark.
    pub generation_before: u64,
    /// Generation after install or swap.
    pub generation_after: u64,
    /// Both marks resolve all references, so the bound is already refined.
    pub dead_bytes: u64,
    /// Distinct canonical bytes collected.
    pub logical_discarded: u64,
    /// SQLite free pages in bytes. PostgreSQL replaces relations in place.
    pub sqlite_reusable: Option<u64>,
    /// Measured reduction in file or relation size.
    pub physical_shrink: u64,
    /// Waste still present in the retained set.
    pub kept_waste: CompactKeptWaste,
    /// Peak temporary space.
    pub peak_temp_bytes: u64,
    /// Artifacts left after settlement.
    pub residue: CompactResidue,
    /// Stored bytes at the mark.
    pub total_stored: u64,
    /// History rows at the mark or replay.
    pub history_rows: u64,
}

/// Assemble the report in wire order, including the reasons for zero values.
pub fn receipt(f: ReceiptFacts) -> CompactReceipt {
    let mut zero_reasons = Vec::new();
    let mut explain = |field, reason| zero_reasons.push(CompactZeroReason { field, reason });
    if f.dead_bytes == 0 {
        let reason = if f.total_stored == 0 {
            "empty-store"
        } else {
            "no-waste"
        };
        explain("deadBytesBound", reason);
        explain("deadBytesRefined", reason);
    }
    if f.logical_discarded == 0 {
        let reason = match (f.history_rows, f.path) {
            (0, _) => "no-history",
            (_, CompactPath::None) => "none-path",
            (_, CompactPath::Rebuild) => "no-waste",
        };
        explain("logicalDiscarded", reason);
    }
    if f.physical_shrink == 0 {
        let reason = match f.path {
            CompactPath::None => "none-path",
            CompactPath::Rebuild if f.dead_bytes == 0 => "no-waste",
            CompactPath::Rebuild => "no-shrink",
        };
        explain("physicalShrink", reason);
    }
    match (f.sqlite_reusable, f.path) {
        (None, _) => explain("backendReusable", "postgresql-in-place"),
        (Some(0), CompactPath::None) => explain("backendReusable", "none-path"),
        (Some(0), CompactPath::Rebuild) => explain("backendReusable", "no-free-pages"),
        (Some(_), _) => {}
    }
    if f.kept_waste.is_empty() {
        explain("keptWaste", "no-waste");
    }
    if f.peak_temp_bytes == 0 {
        explain("peakTempBytes", "none-path");
    }
    CompactReceipt {
        path: f.path,
        generation_before: f.generation_before,
        generation_after: f.generation_after,
        dead_bytes_bound: f.dead_bytes,
        dead_bytes_refined: f.dead_bytes,
        logical_discarded: f.logical_discarded,
        backend_reusable: f.sqlite_reusable.unwrap_or(0),
        physical_shrink: f.physical_shrink,
        kept_waste: f.kept_waste,
        peak_temp_bytes: f.peak_temp_bytes,
        residue: f.residue,
        estimate: true,
        zero_reasons,
    }
}
