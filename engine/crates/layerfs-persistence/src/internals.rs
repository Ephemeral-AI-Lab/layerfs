//! Test-only re-exports for unit checks that must live outside product source
//! (the product-boundary guard refuses test-only attributes in `src/`).
//!
//! Nothing in the product calls these; they exist so an integration test can
//! cover the same §7/§8 helpers the product source used to test in place.
pub use crate::backend::error::BackendError;
#[cfg(feature = "store-fault")]
pub use crate::backend::fault;
pub use crate::backend::postgresql::compact::{decode_kept_waste, encode_kept_waste, report};
pub use crate::backend::postgresql::compact::{
    effective_rank, standby_satisfied, sync_name, sync_rank, takes_rebuild_path, Replica,
};
pub use crate::backend::postgresql::objects::probe::{
    reads as postgresql_reads, Outcome as PostgresReadOutcome, Read as PostgresRead,
};
pub use crate::backend::postgresql::objects::read::placed as postgresql_placed;
pub use crate::backend::postgresql::session::pipeline::{
    Refusal as PipelineRefusal, Reply as PipelineReply, Request as PipelineRequest, UnitStatements,
};
pub use crate::backend::postgresql::session::rows::sqlstate;
pub use crate::backend::postgresql::session::transaction::TypedQuery;
pub use crate::backend::sqlite::compact::{
    db_error, io_error, peak_temp_bytes, receipt, reserve, source_mmap, staged_windows, trim,
    verify_inode_blocks, windows, PackLengths, PackScan, Rewritten, StagedLocators, Window,
    GAP_BYTES, SRC_MMAP_BYTES, WINDOW_BYTES,
};
pub use crate::backend::sqlite::metadata::locations::locate_width;
pub use crate::gc::compact::{cap_delta_references, DELTA_BASE_REFERENCES_CAP};
pub use crate::history::spill::{Space, BUDGET_BYTES, LEAST_BUDGET_BYTES};
pub use crate::storage::spill::packs::{
    room as pack_spill_room, spilled_bytes as pack_spill_bytes,
};
pub use crate::upgrade::chain::{
    check_chain as upgrade_check_chain, plan as upgrade_plan, run as upgrade_run,
    Step as UpgradeStep,
};

/// [`crate::MergeScratch::pack_spills`] with a process budget of
/// `process_bytes` instead of `SPILL_PROCESS_BYTES` (#414).
pub fn pack_spills_within(
    scratch: &crate::MergeScratch,
    process_bytes: usize,
) -> Option<std::sync::Arc<dyn layerfs_storage::port::PackSpills>> {
    scratch.pack_spills_within(process_bytes)
}

/// What a new pack spill file in `directory` names itself in its refusals
/// (#414: "pack spill", not "merge spill").
pub fn pack_spill_label(
    directory: &std::path::Path,
) -> Result<&'static str, layerfs_storage::port::PersistenceError> {
    let folder = crate::storage::spill::packs::PackSpillFolder {
        directory: directory.into(),
        process_bytes: 0,
    };
    folder.file().map(|file| file.spill.what())
}

/// Last recorded failure from a Store's SQLite WAL checkpointer thread, if any.
#[cfg(feature = "store-fault")]
pub fn checkpointer_failure(handles: &crate::SqliteHandles) -> Option<String> {
    handles.checkpoint_failure()
}

/// One shipped upgrade step's data: `(from, to, raw encodings, variants)`.
pub type StepData = (i64, i64, &'static [(i64, i64)], &'static [&'static str]);

/// The SQLite chain's steps, oldest first, and its floor.
pub fn sqlite_upgrade_steps() -> (Vec<StepData>, i64) {
    use crate::backend::sqlite::upgrade::step::{Chain, Shipped};
    let data = Shipped::steps()
        .iter()
        .map(|s| (s.from, s.to, s.raw, s.variants))
        .collect();
    (data, Shipped::FLOOR)
}

/// What a test needs to run a SQLite upgrade with a small step of its own:
/// this release ships none.
pub use crate::backend::sqlite::upgrade::step::{
    Chain as SqliteUpgradeChain, Context as SqliteUpgradeContext,
};

/// [`crate::upgrade::upgrade_sqlite`] through the steps of `C`.
pub fn sqlite_upgrade_through<C: SqliteUpgradeChain>(
    path: &std::path::Path,
    request: &crate::upgrade::UpgradeRequest<'_>,
    phase: &mut dyn FnMut(&'static str),
) -> Result<crate::upgrade::UpgradeReport, crate::upgrade::UpgradeError> {
    crate::backend::sqlite::upgrade::run::upgrade_through::<C>(path, None, request, phase)
}

/// [`crate::upgrade::sqlite_format_evidence`] as the steps of `C` read it.
pub fn sqlite_format_evidence_through<C: SqliteUpgradeChain>(
    path: &std::path::Path,
) -> Result<crate::upgrade::FormatEvidence, crate::upgrade::UpgradeError> {
    crate::backend::sqlite::upgrade::run::evidence_through::<C>(path)
}

/// `(schema, acquisition * 3 + layout)` of a SQLite `user_version`.
pub fn sqlite_decode_user_version(user_version: i64) -> Option<(i64, i64)> {
    crate::backend::sqlite::upgrade::format::decode(user_version)
}

/// For a schema-5 `user_version`: the frozen source of the latest schema and
/// the source this build's schema constants write.
pub fn sqlite_target_and_current_source(user_version: i64) -> (String, String) {
    let selection = crate::backend::sqlite::upgrade::verify::selection(user_version);
    (
        crate::backend::sqlite::upgrade::frozen::source_v5(user_version),
        crate::backend::sqlite::schema::source(selection),
    )
}

/// One inode value block's values (`blocks::values::decode`).
pub fn decode_value_block(
    first: u32,
    last: u32,
    body: &[u8],
) -> Result<Vec<[u8; layerfs_content::inode_leaf::INODE_VALUE_BYTES]>, BackendError> {
    crate::storage::blocks::values::decode(first, last, body)
}

/// The sum that ends a block's body (`blocks::frame::crc32c`).
pub fn block_sum(body: &[u8]) -> u32 {
    crate::storage::blocks::frame::crc32c(body)
}

/// One binding hint block's hints (`blocks::hints::decode`).
pub fn decode_hint_block(
    group: i64,
    body: &[u8],
) -> Result<Vec<layerfs_history::records::BindingHint>, BackendError> {
    crate::storage::blocks::hints::decode(group, body)
}

/// The two-key advisory lock `(class, key)` of the lane barrier of the Store
/// in `schema` (`session::profile::barrier_key`), so a test can tell its own
/// Store's barrier from other Stores' in a shared database.
pub fn postgresql_barrier_key(schema: &str) -> (i32, i32) {
    crate::backend::postgresql::session::profile::barrier_key(schema)
}

/// The two-key advisory lock of the Store lane of the Store in `schema`
/// (`session::profile::store_lane_key`): a Commit's transaction takes it
/// shared and a lane write exclusively, and a sweep tries it shared.
#[must_use]
pub fn postgresql_store_lane_key(schema: &str) -> (i32, i32) {
    crate::backend::postgresql::session::profile::store_lane_key(schema)
}

/// The two-key advisory lock of `branch` in the Store in `schema`
/// (`session::profile::branch_key`): a Commit on that Branch takes it
/// exclusively, and a sweep before it deletes a label on the Branch.
#[must_use]
pub fn postgresql_branch_key(schema: &str, branch: &[u8]) -> (i32, i32) {
    crate::backend::postgresql::session::profile::branch_key(schema, branch)
}

/// The refusal a held publication answers when its own label is gone.
#[must_use]
pub fn holder_gone() -> layerfs_history::HistoryError {
    crate::gc::fence::HOLDER_GONE
}

/// The PostgreSQL inode value block read's text for the Store schema
/// `schema` (`postgresql::metadata::values::values_sql`), so a test can
/// explain its plans and run it against an oracle.
pub fn postgresql_values_sql(schema: &str) -> String {
    crate::backend::postgresql::metadata::values::values_sql(schema)
}

/// The two statements of a full open check that read the schema's tables
/// (`postgresql::schema`), so a test can compare them with the information
/// schema's views.
pub fn postgresql_open_texts() -> [&'static str; 2] {
    use crate::backend::postgresql::schema::{COLUMNS, TABLE_NAMES};
    [TABLE_NAMES, COLUMNS]
}

/// Statements that a connection may run by one plan for any values, as the
/// sessions of a Store send them ([`postgresql_kept_texts`]).
pub struct KeptTexts {
    /// The reads by key that show the planner no array, each by a short name.
    pub reads: Vec<(&'static str, String)>,
    /// The history's reads of many rows by key, whose values the planner sees.
    pub history: Vec<(&'static str, String)>,
    /// What begins the transaction of a publish, a fused Commit or a mount,
    /// and what each sends in it.
    pub publish_begin: String,
    pub publish: Vec<(&'static str, String)>,
}

/// The [`KeptTexts`] of the Store of `handles`, so a test can explain them.
pub fn postgresql_kept_texts(handles: &crate::PostgresHandles) -> KeptTexts {
    use crate::backend::postgresql::{history, metadata, objects, session::prepare::fenced};
    use metadata::{chains, locations};
    use objects::{publish, publish_flight, read};
    let settings = &handles.storage.session.settings;
    let schema = &settings.schema;
    let alone = |sql: &str| fenced(&sql.replace("{schema}", schema), schema);
    let names = [
        "chains",
        "chains and packs",
        "ranges",
        "values",
        "packs",
        "chains and groups",
    ];
    let mut reads: Vec<_> = names
        .into_iter()
        .zip(history::mount::reader_texts(schema))
        .collect();
    reads.extend([
        ("locate", alone(locations::LOCATE)),
        ("locate twice", alone(&locations::diagnostic_sql())),
        (
            "chains and base packs",
            history::mount::with_roots(chains::WHOLE_PACKS, schema),
        ),
        ("ranges each", alone(&read::classified_sql(schema))),
        ("whole packs", alone(&read::read_sql(schema))),
        ("heads ahead", read::expect_sql(schema)),
        ("prefixes", read::prefixes_sql(schema)),
    ]);
    let named = |key| {
        let sql = history::statements::arrays(key).or(history::statements::qualified(key));
        alone(&sql.expect("a shipped statement").replace("{s}", schema))
    };
    let names = [
        "packs",
        "rows",
        "head",
        "held head",
        "hints",
        "Commit",
        "line",
        "new line",
        "advance",
        "epoch",
    ];
    let fused_texts = history::fused::texts(schema);
    assert_eq!(
        names.len(),
        fused_texts.len(),
        "fused publish names must match fused::texts"
    );
    let mut writes: Vec<_> = names.into_iter().zip(fused_texts).collect();
    let mount = history::mount::insert_sql().expect("a shipped statement");
    writes.extend([
        ("plain rows", publish::ROWS.to_owned()),
        ("lists to clear", publish_flight::r5_clear_sql(schema)),
        ("mount", mount),
    ]);
    KeptTexts {
        reads,
        history: vec![
            ("hint blocks", named("hint_blocks_of_groups")),
            ("newest hint blocks", named("hint_blocks_recent")),
            ("publications", named("layerstack_publications")),
            ("Commits by prefix", named("commit_identity_range")),
            ("Layers by prefix", named("layerstack_identity_range")),
        ],
        publish_begin: settings.publish_begin(),
        publish: writes,
    }
}

/// The statements of the Store in `schema` that are sent as a transaction of
/// one message (`postgresql::session::alone`), so a test can run them outside
/// of one.
pub fn postgresql_alone_texts(schema: &str) -> [String; 2] {
    use crate::backend::postgresql::metadata::allocation::{alone_sql, give_back_sql};
    [alone_sql(schema), give_back_sql(schema)]
}

/// One pipelined flight on the session of `handles`
/// (`postgresql::session::pipeline`): every request sent before any reply is
/// awaited, every reply returned in order. Stage 2 of #768 sends a Commit
/// this way; until then only the pipeline's own test calls it.
pub fn postgresql_pipeline(
    handles: &crate::PostgresHandles,
    requests: &[PipelineRequest<'_>],
) -> Result<Vec<Result<PipelineReply, PipelineRefusal>>, BackendError> {
    handles.storage.session.pipeline(requests)
}

/// One read-only autocommit flight of independent fenced queries on `handles`
/// (layerfs-project#290 R2). Works on read-only and writable sessions alike.
pub fn postgresql_read_flight(
    handles: &crate::PostgresHandles,
    queries: &[TypedQuery<'_>],
) -> Result<Vec<Result<Vec<postgres::Row>, BackendError>>, BackendError> {
    handles
        .storage
        .session
        .read_immutable(|tx| tx.typed_flight(queries))
}

/// The replies of one flight, and whether the session is still trusted.
pub type FlightReplies = (Vec<Result<PipelineReply, PipelineRefusal>>, bool);

/// One writer turn of the session of `handles` for a write unit (#818 I3b,
/// `DecidedTurn::prepare_unit` / `send_in_unit`): the test drives the
/// unit's flights through [`UnitTurn`]; the turn's end rolls back a unit
/// still open.
pub fn postgresql_unit<T>(
    handles: &crate::PostgresHandles,
    run: impl FnOnce(&mut UnitTurn<'_, '_>) -> Result<T, BackendError>,
) -> Result<T, BackendError> {
    let session = &handles.storage.session;
    let begin = session.settings.write_begin(true);
    let release =
        crate::backend::postgresql::session::profile::barrier_leftover(&session.settings.schema);
    session.decided_turn(|turn| {
        turn.ready()?;
        run(&mut UnitTurn {
            turn,
            begin,
            release,
        })
    })
}

/// A writer turn [`postgresql_unit`] holds.
pub struct UnitTurn<'a, 's> {
    turn: &'a mut crate::backend::postgresql::session::pipeline::DecidedTurn<'s>,
    /// The unit's `BEGIN`: a write that takes the lane row and barrier.
    pub begin: String,
    /// The failure path's release of a leftover barrier key.
    pub release: String,
}

impl UnitTurn<'_, '_> {
    /// `DecidedTurn::prepare_unit`.
    pub fn prepare(&mut self, texts: &[&str]) -> Result<UnitStatements, BackendError> {
        self.turn.prepare_unit(texts)
    }
    /// `DecidedTurn::send_in_unit` with [`Self::release`]; the judge
    /// returns the replies and never answers unknown.
    pub fn send(
        &mut self,
        prepared: &UnitStatements,
        requests: &[PipelineRequest<'_>],
        open: bool,
    ) -> Result<FlightReplies, BackendError> {
        let release = self.release.clone();
        let judge = |replies, trusted| ((replies, trusted), false);
        self.turn
            .send_in_unit(prepared, requests, open, &release, judge)
    }
    /// `DecidedTurn::send`: an ordinary flight of the turn.
    pub fn send_plain(
        &mut self,
        requests: &[PipelineRequest<'_>],
    ) -> Result<FlightReplies, BackendError> {
        self.turn
            .send(requests, |replies, trusted| ((replies, trusted), false))
    }
    /// `DecidedTurn::count_unit`.
    pub fn count(&mut self, committed: bool) {
        self.turn.count_unit(committed);
    }
}

/// One write transaction on the session of `handles` whose body runs
/// `scripts` in order and ignores every refusal, then answers success: what
/// the session reports when a body leaves its transaction aborted (#768).
pub fn postgresql_write_ignoring(
    handles: &crate::PostgresHandles,
    scripts: &[&str],
) -> Result<(), BackendError> {
    use crate::backend::postgresql::session::transaction::Mode;
    handles
        .storage
        .session
        .run_as(Mode::Write, |tx| -> Result<(), BackendError> {
            for script in scripts {
                let _ = tx.batch(script);
            }
            Ok(())
        })
}

/// A fused Commit made at `time_ms` (`Committer::commit_at`): the
/// PostgreSQL identity is then the same for the same request, so a test can
/// make one that already exists.
pub fn fused_commit_at(
    committer: &crate::Committer,
    tail: Option<&layerfs_storage::port::Publication>,
    stack: layerfs_history::LayerStackId,
    request: &layerfs_history::records::CommitRequest,
    time_ms: i64,
) -> Result<layerfs_history::records::CommitOutcome, crate::Fused> {
    committer.commit_at(tail, stack, request, &[], Some(time_ms))
}

/// One PostgreSQL mount registration as the one message alone (#768 step
/// B): `true` when it admitted (the keys held with the op), `false` when it
/// refused with nothing written and no key held, where the registration
/// continues statement by statement.
pub fn mount_one_message(
    history: &crate::HistoryProvider,
    intent: &layerfs_history::records::GcIntent,
) -> layerfs_history::HistoryResult<bool> {
    crate::gc::admission::intents::one_message(history, intent, None).map(|read| read.is_some())
}

/// Whether the statement-by-statement registration's checks refuse
/// `intent` before settling anything (the Branch probe and the conflict
/// scan the one message encodes).
pub fn mount_separately_refuses(
    history: &crate::HistoryProvider,
    intent: &layerfs_history::records::GcIntent,
) -> layerfs_history::HistoryResult<bool> {
    crate::gc::admission::intents::separately_refuses(history, intent)
}

/// One registration statement by statement, as a refusal of the one
/// message continues.
pub fn register_separately(
    history: &crate::HistoryProvider,
    intent: &layerfs_history::records::GcIntent,
) -> layerfs_history::HistoryResult<()> {
    crate::gc::admission::intents::register_separately(history, intent)
}

/// The PostgreSQL chain's steps, oldest first, and its floor.
pub fn postgresql_upgrade_steps() -> (Vec<StepData>, i64) {
    let steps = crate::backend::postgresql::upgrade::step::steps();
    let data = steps
        .iter()
        .map(|s| (s.from, s.to, s.raw, s.variants))
        .collect();
    (data, crate::backend::postgresql::upgrade::step::FLOOR)
}

/// For PostgreSQL with or without the acquisition tables: the last step's
/// frozen target source and the source this build's schema constants write.
pub fn postgresql_target_and_current_source(acquisition: bool) -> (String, String) {
    (
        crate::backend::postgresql::upgrade::frozen::source_v8(acquisition),
        crate::backend::postgresql::schema::recorded_source(acquisition),
    )
}

/// The frozen PostgreSQL column definition of a latest-schema Store that was
/// upgraded from schema 3.
pub fn postgresql_upgraded_columns(acquisition: bool) -> String {
    crate::backend::postgresql::upgrade::frozen::columns_v8(acquisition, true)
}

/// The frozen schema-6 PostgreSQL source and the column definitions of a
/// fresh schema-6 Store (the shape step 6 -> 7 recognizes as `"6"`).
pub fn postgresql_v6_source_and_columns(acquisition: bool) -> (String, String) {
    use crate::backend::postgresql::upgrade::frozen;
    (
        frozen::source_v6(acquisition),
        frozen::columns_v6(acquisition, false),
    )
}

/// One bound value of a sweep scan, mirroring the crate-internal `Param` so
/// the public seam never names the private backend type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SweepParam {
    /// An `i64`.
    I64(i64),
    /// A `TEXT` value.
    Text(String),
    /// A `BLOB` value.
    Bytes(Vec<u8>),
    /// A nullable `BLOB`.
    OptionalBytes(Option<Vec<u8>>),
    /// A nullable `TEXT`.
    OptionalText(Option<String>),
}

impl From<crate::backend::seam::Param> for SweepParam {
    fn from(value: crate::backend::seam::Param) -> Self {
        match value {
            crate::backend::seam::Param::I64(value) => Self::I64(value),
            crate::backend::seam::Param::Text(value) => Self::Text(value),
            crate::backend::seam::Param::Bytes(value) => Self::Bytes(value),
            crate::backend::seam::Param::OptionalBytes(value) => Self::OptionalBytes(value),
            crate::backend::seam::Param::OptionalText(value) => Self::OptionalText(value),
        }
    }
}

impl From<&SweepParam> for crate::backend::seam::Param {
    fn from(value: &SweepParam) -> Self {
        match value {
            SweepParam::I64(value) => Self::I64(*value),
            SweepParam::Text(value) => Self::Text(value.clone()),
            SweepParam::Bytes(value) => Self::Bytes(value.clone()),
            SweepParam::OptionalBytes(value) => Self::OptionalBytes(value.clone()),
            SweepParam::OptionalText(value) => Self::OptionalText(value.clone()),
        }
    }
}

/// The statement pair one sweep scan ran: the key, the exact `&'static str`
/// the resolver returns for it, and the values bound.
#[derive(Clone, Debug)]
pub struct SweepScan {
    /// The statement key the sweep resolved (`gc_intent_*_locked` on
    /// PostgreSQL, the plain key on SQLite).
    pub key: &'static str,
    /// The exact text [`crate::internals::sweep_locked_text`] resolves for
    /// `key`, not a copy.
    pub statement: &'static str,
    /// The values bound, in parameter order.
    pub params: Vec<SweepParam>,
}

/// One scanned conflict-set row: the decoded intent plus the two raw cells
/// the sweep's tuple needs (`evidence`, and `updated_ms` on PostgreSQL).
#[derive(Clone, Debug)]
pub struct SweepCandidate {
    /// The statement pair that produced the row.
    pub scan: SweepScan,
    /// The operation id.
    pub op_id: [u8; 16],
    /// The recorded owner runtime token.
    pub owner_runtime: Option<String>,
    /// The recorded owner boot token.
    pub owner_boot: Option<String>,
    /// The raw `evidence` column (NULL when the intent carried no place).
    pub evidence: Option<String>,
    /// The raw `updated_ms` column; `None` on SQLite, whose tuple omits it.
    pub updated_ms: Option<i64>,
    /// The `intent_row`-decoded intent.
    pub intent: layerfs_history::records::GcIntent,
}

/// One applied sweep batch, as the bounded-scan seam records it.
#[derive(Clone, Debug)]
pub struct SweepBatch {
    /// The statement key the batch resolved.
    pub key: &'static str,
    /// The exact text the batch ran.
    pub statement: &'static str,
    /// The values bound.
    pub params: Vec<SweepParam>,
    /// Candidates judged by this batch (at most the batch size).
    pub examined: usize,
    /// Rows this batch released.
    pub released: usize,
}

/// What one armed sweep trace observed.
#[derive(Clone, Debug, Default)]
pub struct SweepTrace {
    /// The batches applied, in order.
    pub batches: Vec<SweepBatch>,
    /// Rows the whole sweep released.
    pub released: usize,
    /// Rows the sweep left behind.
    pub left: usize,
    /// Why the rows were left (`busy`, `unknown`, `too-many`, `row-changed`).
    pub reason: Option<&'static str>,
}

/// The fixed batch size of one locking scan, as the generated `_locked` texts
/// carry it.
#[must_use]
pub fn sweep_batch_size() -> usize {
    crate::gc::admission::sweep::BATCH
}

/// The most candidates one sweep examines before it leaves the rest.
#[must_use]
pub fn sweep_candidate_cap() -> usize {
    crate::gc::admission::sweep::MAX_CANDIDATES
}

/// The `_locked` sibling text of one plain intent-scope key, from the
/// PostgreSQL resolver (the same `include_str!` the engine resolves).
#[must_use]
pub fn sweep_locked_text(plain_key: &str) -> Option<&'static str> {
    let key = crate::gc::admission::sweep::locked_key(plain_key)?;
    crate::backend::postgresql::history::statements::statement(key).ok()
}

/// The plain intent-scope text of one key, from the shared SQLite resolver.
#[must_use]
pub fn sweep_plain_text(key: &str) -> Option<&'static str> {
    crate::backend::sqlite::history::history(key).ok()
}

/// The six generated `_locked` texts as `(key, exact text)`.
#[must_use]
pub fn sweep_rendered_texts() -> Vec<(&'static str, &'static str)> {
    [
        "gc_intent_ops_branch_locked",
        "gc_intent_ops_project_locked",
        "gc_intent_ops_store_locked",
        "gc_intent_all_branch_locked",
        "gc_intent_all_project_locked",
        "gc_intent_all_store_locked",
    ]
    .into_iter()
    .filter_map(|key| {
        crate::backend::postgresql::history::statements::statement(key)
            .ok()
            .map(|text| (key, text))
    })
    .collect()
}

/// The PostgreSQL tuple-conditioned release text, prepared by a PG test.
///
/// # Panics
///
/// Panics only when the shipped `gc_intent_release_tuple` key is absent from
/// the statement map, which the crate's own map makes impossible.
#[must_use]
pub fn postgresql_release_tuple_text() -> &'static str {
    crate::backend::postgresql::history::statements::statement("gc_intent_release_tuple")
        .expect("the PostgreSQL release_tuple text is shipped")
}

/// The SQLite tuple-conditioned release text.
///
/// # Panics
///
/// Panics only when the shipped `gc_intent_release_tuple` key is absent from
/// the statement map, which the crate's own map makes impossible.
#[must_use]
pub fn sqlite_release_tuple_text() -> &'static str {
    crate::backend::sqlite::history::history("gc_intent_release_tuple")
        .expect("the SQLite release_tuple text is shipped")
}

/// Scans the conflict set an admission of `intent` judged, without deleting
/// anything: the item-5 seam's capture.
///
/// # Errors
///
/// Returns the statement map's `Integrity` refusal for an unknown key and the
/// engine's own history error for a failed scan.
pub fn sweep_scan(
    history: &crate::HistoryProvider,
    intent: &layerfs_history::records::GcIntent,
) -> layerfs_history::HistoryResult<Vec<SweepCandidate>> {
    let (key, params) = crate::gc::admission::intents::conflict_pair(intent);
    let scanned = crate::gc::admission::sweep::scan_candidates(history, key, params, true, intent)?;
    Ok(scanned
        .into_iter()
        .map(|scanned| SweepCandidate {
            scan: SweepScan {
                key: scanned.key,
                statement: scanned.statement,
                params: scanned.params.into_iter().map(Into::into).collect(),
            },
            op_id: scanned.row.intent.op_id,
            owner_runtime: scanned.row.intent.owner_runtime.clone(),
            owner_boot: scanned.row.intent.owner_boot.clone(),
            evidence: scanned.row.evidence.clone(),
            updated_ms: scanned.row.updated_ms,
            intent: scanned.row.intent,
        })
        .collect())
}

/// Applies one captured candidate through the tuple-conditioned delete in its
/// own write transaction; returns the rows released (0 = the row changed,
/// kept).
///
/// # Errors
///
/// Returns the engine's history error when its write transaction fails; a
/// `Busy` or `Unknown` outcome leaves the row for the next attempt.
pub fn apply_sweep_candidate(
    history: &crate::HistoryProvider,
    candidate: &SweepCandidate,
) -> layerfs_history::HistoryResult<usize> {
    let row = crate::gc::admission::sweep::SweepRow {
        intent: candidate.intent.clone(),
        evidence: candidate.evidence.clone(),
        updated_ms: candidate.updated_ms,
    };
    crate::gc::admission::sweep::apply_candidate(history, &row)
}

/// Arms a sweep trace on this thread, returning (and saving) an outer one.
#[must_use]
pub fn sweep_trace_start() -> SweepTraceGuard {
    SweepTraceGuard {
        previous: crate::gc::admission::sweep::trace_start(),
        finished: false,
    }
}

/// A thread-scoped sweep trace [`sweep_trace_start`] armed.
pub struct SweepTraceGuard {
    previous: Option<crate::gc::admission::sweep::Trace>,
    finished: bool,
}

impl SweepTraceGuard {
    /// Ends the trace, restores the outer one and returns what it observed.
    #[must_use]
    pub fn finish(mut self) -> SweepTrace {
        let trace = crate::gc::admission::sweep::trace_finish(self.previous.take());
        self.finished = true;
        SweepTrace {
            batches: trace
                .batches
                .into_iter()
                .map(|batch| SweepBatch {
                    key: batch.key,
                    statement: batch.statement,
                    params: batch.params.into_iter().map(Into::into).collect(),
                    examined: batch.examined,
                    released: batch.released,
                })
                .collect(),
            released: trace.released,
            left: trace.left,
            reason: trace.reason,
        }
    }
}

impl Drop for SweepTraceGuard {
    fn drop(&mut self) {
        if !self.finished {
            let _ = crate::gc::admission::sweep::trace_finish(self.previous.take());
        }
    }
}
