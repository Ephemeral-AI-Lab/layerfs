//! `SqliteHandles` compaction: the §7 orchestration (mark, build, verify, install).

use crate::gc::compact::{CompactReceipt, CompactRequest};
use crate::gc::metrics::RunMetrics;
use crate::SqliteHandles;
use layerfs_history::error::{HistoryError, HistoryResult};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use {
    super::{
        artifacts::{remove_op_record, scratch_paths},
        build::{build, live_page_metrics, BuildInput},
        install::{
            abort_before_install, abort_run, install_fence, prepare_target, prepare_working_rows,
            settle, settle_leftover, sidecar_present, sync_directory,
        },
        lengths::PackLengths,
        op::{now_ms, stop_at, InstalledReport},
        receipt::receipt,
        staged::StagedLocators,
        types::{io_error, seal_error},
        verify::{live_tuple, sealed_state, verify, VerifyInput},
    },
    crate::{
        backend::seam::Param,
        gc::{
            compact::{CompactFailpoint, CompactKeptWaste, CompactPath, CompactResidue},
            metrics::CompactPhase,
        },
    },
    layerfs_history::records::{GcIntent, GcIntentKind, GcScopeKind},
    std::sync::Arc,
};

/// The history statement that reads the stored lengths of the packs after
/// one pack, a bounded piece of them.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const PACK_LENGTHS: &str = "gc_pack_lengths";
/// Packs one piece reads.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const PACK_LENGTH_ROWS: i64 = 4096;

impl SqliteHandles {
    /// Runs one §7 SQLite Store compaction on this Store's own machine.
    ///
    /// The call consumes the handles like [`Self::seal`]: it checkpoints and
    /// closes the sole session, and a rebuild installs a new file at `G + 1`.
    /// It takes the Store's exclusive writer lane before its admission intent,
    /// so no admitted writer can interleave between the mark, the seal and the
    /// rename. The caller reopens the Store afterwards.
    ///
    /// A definite failure before the rename removes the artifact set and leaves
    /// the old Store unchanged apart from the seal's checkpoint. A rename or
    /// directory-fsync failure is installed-but-uncertain: the new file and the
    /// op record are kept for the next `store.compact` to judge (§9).
    pub fn compact(self, request: &CompactRequest) -> HistoryResult<CompactReceipt> {
        self.compact_observed(request, &mut |_| {})
    }

    /// [`Self::compact`], telling `on_phase` each phase as it starts (`mark`,
    /// `build`, `verify`, `install`). The observer changes nothing about the
    /// run; `store.status` stays the record another process reads.
    pub fn compact_observed(
        self,
        request: &CompactRequest,
        on_phase: &mut dyn FnMut(&'static str),
    ) -> HistoryResult<CompactReceipt> {
        let mut on_progress = |phase: &'static str, bytes: Option<(u64, u64)>| {
            if bytes.is_none() {
                on_phase(phase);
            }
        };
        self.compact_observed_progress(request, &mut on_progress)
    }

    /// [`Self::compact_observed`], also reporting byte counts (`Some((done, total))`)
    /// during `build`.
    pub fn compact_observed_progress(
        self,
        request: &CompactRequest,
        on_progress: &mut dyn FnMut(&'static str, Option<(u64, u64)>),
    ) -> HistoryResult<CompactReceipt> {
        let mut metrics = RunMetrics::start(None, on_progress);
        let result = self.compact_measured(request, &mut metrics);
        metrics.finish(result.as_ref(), None);
        result
    }

    /// The measured body of [`Self::compact`]; `metrics` observes it.
    pub(crate) fn compact_measured(
        self,
        request: &CompactRequest,
        metrics: &mut RunMetrics,
    ) -> HistoryResult<CompactReceipt> {
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (request, metrics);
            Err(HistoryError::Unsupported("SQLite Store compaction"))
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            if request.stopped() {
                metrics.begin_phase(CompactPhase::Mark);
                metrics.end_phase();
                return Err(HistoryError::Stopped);
            }
            let SqliteHandles {
                storage,
                history,
                acquisition,
            } = self;
            let session = storage.session.clone();
            let store = session.path.clone();
            let profile = session.profile.clone();
            let layout = session.layout;
            let acquisition_schema = session.acquisition;
            let synchronous = profile.synchronous;

            // §5.1/§7 admission: a client that holds the Store keeps its
            // sidecars, and the seal cannot remove one its owner keeps: it
            // would fail `Conflict` only after the whole mark. Another
            // process's open descriptions name that client, so the run
            // refuses `Busy` here, before the lane, the intent and the mark,
            // and leaves no artifact or op record. A crash remnant has no
            // description and is not refused; the next clean seal removes it
            // as before.
            if crate::backend::sqlite::lane::exclusion::held_by_other_process(&store) {
                return Err(HistoryError::Busy);
            }

            prepare_working_rows(&session, &acquisition)?;
            drop(acquisition);

            // §7 step 1: the exclusive lane first, so the generation this run
            // records cannot move between the mark, the seal and the rename.
            let lane = session.hold_lane().map_err(HistoryError::from)?;
            let live = live_tuple(&session)?;
            let generation = u64::try_from(live.generation)
                .map_err(|_| HistoryError::Integrity("Store generation"))?;
            metrics.generation_before = generation;
            if let Some(installed) = settle_leftover(
                &history,
                &store,
                generation,
                metrics,
                request.owner_live,
                &live.catalog_id,
            )? {
                // §9: a leftover judged at `G + 1` was installed; the record
                // answered its §11 report, so this call returns it rather than
                // re-deciding on the already rebuilt Store.
                return Ok(installed);
            }
            // §11 `backendReusable` is the Store's reusable backend space, not
            // the freshly `VACUUM`ed target's free list (which is empty by
            // construction): measure the source Store before the mark, so a
            // rebuild reports the free pages the run judges and reclaims.
            let (source_free, source_page) = live_page_metrics(&session)?;
            let source_reusable = source_free.saturating_mul(source_page);

            let op_id = request.op_id;
            let mut nonce = [0; 16];
            layerfs_os::random::fill(&mut nonce).map_err(io_error)?;
            let (target, visited) = scratch_paths(&store, &live.catalog_id, &op_id, &nonce);
            // Spec 5.1: the operation intent is written inside the mark's one
            // write transaction, *before* the first checkpoint. A `none`
            // decision rolls that transaction back, so the intent (like the
            // transient `kept_node` rows) never reaches the live Store. Its
            // nullable phase stays `None`; older rows are never rewritten.
            let intent = GcIntent::operation(
                op_id,
                GcIntentKind::Compaction,
                GcScopeKind::Store,
                history.catalog_id.as_slice().to_vec(),
            )
            .owned(
                request.owner_runtime.as_deref(),
                request.owner_boot.as_deref(),
            );
            // A live worker owns the marker from admission through settlement.
            // The replacement carrying the report is locked before publication.
            let started = now_ms();
            let mut _marker =
                super::op::write_marker(&store, request, started, &live, [0; 32], None)?;

            metrics.begin_phase(CompactPhase::Mark);
            // Every pack descriptor is fixed while the lane is held, so the
            // §6.4 decision reads them all once instead of asking the Store
            // per reached pack. It reads them inside the mark's transaction,
            // after the walk: in the layout that keeps a pack's payload in
            // its row, the scan visits one table page per pack, and the walk
            // has just read those pages for every pack it reached. The list
            // is bounded: see `PackLengths`.
            // Its file, when it needs one, goes where the mark's sort files
            // go, so it is made when the mark is.
            let mut lengths: Option<PackLengths> = None;
            // The stored bytes of the packs the mark retains.
            let mut live_stored = 0u64;
            // §5.1/§6.3/§8: the registration, the §6.1 closure and the §6.2
            // walk are ONE write transaction. `rebuild` commits it; `none`
            // rolls it back, so §3's `nothing is written` holds in the Store's
            // own file: no `kept_node` row, no `gc_intent` row and no committed
            // WAL frame survive the call. The visited scratch is the separate
            // temp database §6.3 allows; only a `rebuild` writes it, after the
            // decision and before that commit.
            let decided = history.mark_for_compaction(&visited, &intent, |tx, mark| {
                let lengths = lengths.insert(PackLengths::new(mark.sort_space()));
                let mut after = i64::MIN;
                loop {
                    if request.stopped() {
                        return Err(HistoryError::Stopped);
                    }
                    let rows = tx.query(
                        PACK_LENGTHS,
                        vec![Param::I64(after), Param::I64(PACK_LENGTH_ROWS)],
                    )?;
                    for row in &rows {
                        let length = u64::try_from(row.get::<i64>(1)?)
                            .map_err(|_| HistoryError::Integrity("pack length"))?;
                        after = row.get::<i64>(0)?;
                        lengths.push(after, length)?;
                    }
                    if (rows.len() as i64) < PACK_LENGTH_ROWS {
                        break;
                    }
                }
                let total = lengths.total();
                live_stored = lengths.stored(mark.objects().retained_packs())?;
                // A rebuild frees the wholly dead packs and, since it
                // writes partly dead packs again, the dead records the
                // mark found inside retained ones: both count towards
                // the 10%.
                let dead = total
                    .saturating_sub(live_stored)
                    .saturating_add(mark.objects().waste().dead_in_retained_packs_bytes());
                Ok(total > 0 && dead.saturating_mul(10) >= total)
            });
            let (mark, rebuild) = decided.map_err(|error| {
                // The sink never owns a name on a failed exclusive create.
                // Leave uncertain commits for generation-based recovery.
                if !error.unknown() {
                    if !matches!(error, HistoryError::Exists(_)) {
                        let _ = std::fs::remove_file(&visited);
                    }
                    let _ = remove_op_record(&store, &op_id);
                }
                error
            })?;
            let abort = || abort_run(&history, &store, &visited, &op_id);
            let tuple = live_tuple(&session).inspect_err(|_| abort())?;
            let mut lengths = lengths
                .ok_or(HistoryError::Integrity("pack lengths"))
                .inspect_err(|_| abort())?;
            let total = lengths.total();
            let dead = total.saturating_sub(live_stored);
            let mut kept_waste = CompactKeptWaste::from_waste(mark.objects().waste());
            let history_rows = u64::try_from(tuple.history_rows).unwrap_or(0);

            if !rebuild {
                // §3/§6.3 `none`: the mark's write transaction was rolled back,
                // so the live Store keeps no mark state and no admission
                // intent. The visited scratch is written only for a rebuild,
                // so this path created no temporary file and `peakTempBytes`
                // is 0 with the `none-path` reason.
                metrics.end_phase();
                remove_op_record(&store, &op_id)?;
                let _ = sync_directory(&store);
                drop(lane);
                return Ok(receipt(
                    CompactPath::None,
                    generation,
                    generation,
                    dead,
                    0,
                    source_reusable,
                    0,
                    kept_waste,
                    // No scratch is written; the most the mark's sorting and
                    // the pack lengths held together in their unnamed files,
                    // and zero when they wrote none.
                    mark.sort_space().peak_bytes(),
                    CompactResidue::default(),
                    total,
                    history_rows,
                ));
            }

            // The committed intent and visited rows survive a stop at G.
            session.checkpoint_holding().inspect_err(|_| abort())?;
            metrics.end_phase();
            stop_at(request, CompactFailpoint::BeforeSeal)?;
            if request.stopped() {
                abort();
                return Err(HistoryError::Stopped);
            }

            // §7 step 2 onward: seal and rebuild. Only the session remains.
            // §5.1/§9: the admission intent is *not* released here. It is
            // copied into the run's fresh `.lfs-rebuild-*.db`, lives through the build and the
            // install, and the cleanup settle clears it on the installed Store;
            // a definite failure before the rename releases it with a raw
            // delete (the run no longer holds a session), and a crash leaves the
            // op record for the next run to adopt.
            drop(history);
            drop(storage);
            let writer = lane.into_writer();
            let abort_sealed = |error: &HistoryError, owned: bool| {
                if !error.unknown() {
                    abort_before_install(
                        &store,
                        &visited,
                        &op_id,
                        owned.then_some(live.catalog_id.as_slice()),
                    );
                }
            };
            let session = match Arc::try_unwrap(session) {
                Ok(session) => session,
                Err(shared) => {
                    // A definite failure before the seal: the live Store is
                    // unchanged, so its intent is released and the op record
                    // removed. A held clone elsewhere is `Busy`, never unknown.
                    abort_sealed(&HistoryError::Busy, false);
                    // The lane goes first: the other holder may have let go
                    // meanwhile, making this clone the last, and its close
                    // waits for the lane this thread holds (#776 S1).
                    let released = writer.release().map_err(|_| HistoryError::UnknownOutcome);
                    drop(shared);
                    released?;
                    return Err(HistoryError::Busy);
                }
            };
            let (facts, writer) = match session.seal_holding(writer) {
                Ok(sealed) => sealed,
                Err(failure) => {
                    // The returned writer still guards the abort transaction.
                    let _writer = failure.writer;
                    let mapped = seal_error(failure.error);
                    abort_sealed(&mapped, false);
                    return Err(mapped);
                }
            };
            let mut reserved = None;
            let install = || -> HistoryResult<InstalledReport> {
                // §7 step 1.5: the sealed file is about to be read back.
                stop_at(request, CompactFailpoint::BeforeSealRead)?;

                // §7 step 1.5's fence: the seal must not have moved the generation
                // or the heads the mark recorded.
                let (sealed_tuple, sealed_digest) = sealed_state(&facts.path)?;
                if sealed_tuple != tuple {
                    return Err(HistoryError::Conflict("the Store changed after the mark"));
                }
                if sealed_digest != mark.live_heads_digest() {
                    return Err(HistoryError::Conflict(
                        "the Store heads changed after the mark",
                    ));
                }
                stop_at(request, CompactFailpoint::AfterSeal)?;
                if request.stopped() {
                    return Err(HistoryError::Stopped);
                }

                metrics.begin_phase(CompactPhase::Build);
                let mut build_bytes = |done: u64, total: u64| {
                    metrics.report_bytes("build", done, total);
                };
                let built = build(
                    BuildInput {
                        facts: &facts,
                        tuple: &tuple,
                        target: &target,
                        visited: &visited,
                        synchronous,
                        payload_bytes: live_stored,
                        lengths: &mut lengths,
                        kept: mark.objects(),
                        space: mark.sort_space(),
                    },
                    &mut reserved,
                    request,
                    &mut build_bytes,
                )?;
                // §11 `keptWaste` states what the Store keeps when the call
                // returns: after a rebuild, what a mark of the new Store finds.
                // The dead records of the packs this build wrote again are gone
                // from it, so they are no longer kept.
                kept_waste.dead_in_retained_packs_bytes = kept_waste
                    .dead_in_retained_packs_bytes
                    .saturating_sub(built.repacked.marked_dead);
                // A record kept only as a delta base is charged the width a read
                // of it pays, which changed where its group was written again.
                kept_waste.delta_bases_bytes = kept_waste
                    .delta_bases_bytes
                    .saturating_sub(built.repacked.bases_before)
                    .saturating_add(built.repacked.bases_after);
                // The rebuilt Store holds only the blocks a kept leaf reads.
                kept_waste.inode_blocks_bytes = built.inode_blocks_bytes;
                // §11 `peakTempBytes`: the most the run's files hold at one
                // time. Either that was during the mark (its sort files and the
                // pack lengths, counted together by their one space), or it is
                // now: the fresh file, the scratch, what the space still holds
                // and the verification's sorted locators, which join it next.
                let space = mark.sort_space();
                let peak_temp = built
                    .peak_temp_bytes()
                    .saturating_add(space.held_bytes())
                    .saturating_add(StagedLocators::sort_file_bytes(
                        space,
                        mark.objects().len() as u64,
                    ))
                    .max(space.peak_bytes());
                let report = InstalledReport {
                    dead_bytes: dead,
                    logical_discarded: u64::try_from(tuple.canonical)
                        .unwrap_or(0)
                        .saturating_sub(built.canonical),
                    backend_reusable: source_reusable,
                    physical_shrink: facts.bytes.saturating_sub(built.target_bytes),
                    kept_waste,
                    peak_temp,
                    total_stored: total,
                };
                stop_at(request, CompactFailpoint::AfterBuild)?;
                stop_at(request, CompactFailpoint::AfterWalSwitch)?;
                if request.stopped() {
                    return Err(HistoryError::Stopped);
                }
                metrics.end_phase();

                metrics.begin_phase(CompactPhase::Verify);
                verify(
                    VerifyInput {
                        visited: &visited,
                        built: &built,
                        lengths: &mut lengths,
                        mark: &mark,
                        tuple: &tuple,
                        layout,
                        acquisition: acquisition_schema,
                    },
                    request,
                )?;
                stop_at(request, CompactFailpoint::AfterVerify)?;
                metrics.end_phase();

                metrics.begin_phase(CompactPhase::Install);
                // An older engine also needs the exact receipt to settle G + 1.
                _marker = super::op::write_marker(
                    &store,
                    request,
                    started,
                    &tuple,
                    mark.live_heads_digest(),
                    Some(&report),
                )?;
                if let Some(hook) = request.before_install_hook {
                    hook(&facts.path);
                }
                install_fence(&facts, &built.target, &tuple)?;
                let file = reserved
                    .as_ref()
                    .ok_or(HistoryError::Integrity("missing staged Store"))?;
                prepare_target(file)?;
                // The sidecar check again, right before the rename:
                // `prepare_target`'s sync can take seconds, and a connection that
                // bypassed the lane in that window must not leave sidecars beside
                // the file the rename installs (#776 C3).
                if sidecar_present(&facts.path).is_some() {
                    return Err(HistoryError::Conflict("Store sidecar at install"));
                }
                stop_at(request, CompactFailpoint::BeforeInstall)?;
                if request.stopped() {
                    return Err(HistoryError::Stopped);
                }
                if !super::install::still_reserved(file, &built.target) {
                    return Err(HistoryError::Conflict("the staged Store identity changed"));
                }
                // From the rename on, preserve every uncertain result for replay.
                std::fs::rename(&built.target, &facts.path)
                    .map_err(|_| HistoryError::UnknownOutcome)?;
                stop_at(request, CompactFailpoint::DuringRename)?;
                sync_directory(&facts.path).map_err(|_| HistoryError::UnknownOutcome)?;
                stop_at(request, CompactFailpoint::AfterInstall)?;
                Ok(report)
            };
            let report = install().inspect_err(|error| {
                let owned = reserved
                    .as_ref()
                    .is_some_and(|file| super::install::still_reserved(file, &target));
                abort_sealed(error, owned);
            })?;
            drop(reserved);
            writer.release().map_err(|_| HistoryError::UnknownOutcome)?;
            // The marker stays locked across the gap between writer holds.
            if let Some(hook) = request.before_settle_hook {
                hook(&store);
            }
            let residue = settle(&store, request, &tuple.catalog_id)?;
            Ok(report.receipt(generation, history_rows, residue))
        }
    }
}
