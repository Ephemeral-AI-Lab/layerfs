//! `PostgresHandles` compaction: the §8 orchestration (round, settle, entry).

use super::build::build;
use super::cleanup::resolve_lost_commit;
use super::cleanup::settle_leftover;
use super::cleanup::{cleanup, release_completed};
use super::op;
use super::op::clear_round;
use super::op::persist_mark;
use super::op::read_generation;
use super::op::scratch_name;
use super::op::stage;
use super::op::stop;
use super::op::Marked;
use super::receipt::report;
use super::swap::swap;
use super::sync::standby_precheck;
use super::types::PostgresCompactError;
use crate::backend::postgresql::server::access::compaction_missing;
use crate::backend::postgresql::session::connection::Session;
use crate::backend::seam::Param;
use crate::gc::compact::CompactFailpoint;
use crate::gc::compact::CompactKeptWaste;
use crate::gc::compact::CompactPath;
use crate::gc::compact::CompactReceipt;
use crate::gc::compact::CompactRequest;
use crate::gc::compact::CompactResidue;
use crate::gc::metrics::CompactPhase;
use crate::gc::metrics::RunMetrics;
use crate::PostgresHandles;
use layerfs_history::error::HistoryError;
use layerfs_history::error::HistoryResult;
use layerfs_history::records::GcIntent;
use layerfs_history::records::GcIntentKind;
use layerfs_history::records::GcScopeKind;
use layerfs_history::HistoryCatalog;
use std::cell::Cell;
use std::sync::Arc;

/// One round after admission: mark, decide, build, swap, cleanup.
pub(crate) fn round(
    handles: &PostgresHandles,
    session: &Arc<Session>,
    schema: &str,
    request: &CompactRequest,
    metrics: &mut RunMetrics,
    standby_refused: &Cell<bool>,
) -> HistoryResult<CompactReceipt> {
    metrics.begin_phase(CompactPhase::PostgresMark);
    let Marked {
        mark,
        tuple,
        live,
        rebuild,
    } = op::mark(session, schema)?;
    // §11 `markBytes`: the distinct live-pack body bytes this mark read.
    metrics.mark_bytes = Some(mark.mark_bytes());
    let stored = u64::try_from(tuple.stored).unwrap_or(0);
    let dead_bytes = stored.saturating_sub(u64::try_from(live).unwrap_or(0));
    // The scratch name is the Store's catalog identity, not this caller's
    // operation id: a crash on another machine can still name the artifact.
    let scratch = scratch_name(handles.history.catalog_id.as_slice());
    let mark_dead = persist_mark(session, schema, &mark, &tuple, &scratch, request, rebuild)?;
    let generation = u64::try_from(tuple.generation).unwrap_or(0);
    let kept = CompactKeptWaste::from_waste(mark.objects().waste());
    if !rebuild {
        metrics.end_phase();
        clear_round(session, schema, Some(dead_bytes))?;
        return Ok(report(
            CompactPath::None,
            generation,
            generation,
            dead_bytes,
            dead_bytes,
            0,
            0,
            0,
            kept,
            0,
            CompactResidue::default(),
            stored,
            mark.history().len() as u64,
        ));
    }
    metrics.end_phase();
    // Phases B and S. A definite failure here leaves the live Store at `G`
    // (the swap rolled back, or never began). The op row and any scratch stay
    // for the next round's §9 cleanup, but the round drops its owner identity
    // before the caller releases the exclusive key: an op still naming this
    // live session would let the next compaction judge it a lost `COMMIT` and
    // terminate a healthy connection (#776 P1). An unknown outcome (a lost
    // reply, or a stop point) keeps the owner for the §8 recovery.
    let swapped = (|| {
        stop(
            request,
            CompactFailpoint::PostgresAfterMark,
            session,
            schema,
            "mark",
        )?;
        // §11: the op row names the live phase while the run is in it.
        stage(session, |tx| {
            tx.batch(&format!(
                "UPDATE {schema}.gc_op SET phase='build' WHERE id=1"
            ))?;
            Ok(())
        })?;
        if request.stopped() {
            return Err(HistoryError::Stopped);
        }
        metrics.begin_phase(CompactPhase::PostgresBuild);
        let mut built = build(session, schema, &scratch, &mark, &tuple, request)?;
        metrics.end_phase();
        built.dead.logical = mark_dead.logical;
        stop(
            request,
            CompactFailpoint::PostgresAfterBuild,
            session,
            schema,
            "build",
        )?;
        if request.stopped() {
            return Err(HistoryError::Stopped);
        }
        metrics.begin_phase(CompactPhase::PostgresSwap);
        swap(
            session,
            schema,
            &tuple,
            &mark,
            &built,
            &request.op_id,
            standby_refused,
        )
    })();
    let swapped = match swapped {
        Ok(swapped) => swapped,
        Err(error) => {
            if !standby_refused.get() && !error.unknown() {
                let _ = stage(session, |tx| {
                    tx.batch(&format!(
                        "UPDATE {schema}.gc_op \
                            SET pid=NULL, backend_start=NULL, usename=NULL WHERE id=1"
                    ))?;
                    Ok(())
                });
            }
            return Err(error);
        }
    };
    metrics.end_phase();
    stop(
        request,
        CompactFailpoint::PostgresAfterSwap,
        session,
        schema,
        "swap",
    )?;
    // §11: the collected objects' canonical bytes, deduplicated by object id,
    // not the history rows' `logical` sum (which double counts shared trees).
    let logical_discarded = u64::try_from(swapped.dead.canonical).unwrap_or(0);
    metrics.begin_phase(CompactPhase::PostgresCleanup);
    cleanup(
        session,
        schema,
        swapped.dead,
        false,
        Some(request.op_id),
        Some(&scratch),
    )?;
    let shrink = swapped
        .physical_before
        .saturating_sub(swapped.physical_after);
    Ok(report(
        CompactPath::Rebuild,
        generation,
        generation + 1,
        dead_bytes,
        dead_bytes,
        logical_discarded,
        0,
        shrink,
        kept,
        swapped.peak_temp,
        CompactResidue::default(),
        stored,
        mark.history().len() as u64,
    ))
}

/// True while the schema holds an Init or merge working row. Admission
/// already refuses a live Init/merge intent; this catches leftover rows of
/// an operation whose intent was lost, which Phase C must not wipe silently.
pub(crate) fn unfinished_work(session: &Arc<Session>, schema: &str) -> HistoryResult<bool> {
    stage(session, |tx| {
        for table in [
            "merge_operation",
            "merge_record",
            "init_operation",
            "init_entry",
            "init_host_file",
        ] {
            let name = format!("{schema}.{table}");
            let rows = tx.query(
                "SELECT (to_regclass($1) IS NOT NULL)::int",
                vec![Param::Text(name.clone())],
            )?;
            if rows
                .first()
                .map(|row| row.get::<i64>(0))
                .transpose()?
                .unwrap_or(0)
                == 0
            {
                continue;
            }
            let rows = tx.query(&format!("SELECT count(*) FROM {name}"), Vec::new())?;
            if rows
                .first()
                .map(|row| row.get::<i64>(0))
                .transpose()?
                .unwrap_or(0)
                > 0
            {
                return Ok(true);
            }
        }
        Ok(false)
    })
}

/// Runs one §8 PostgreSQL Store compaction on this Store's session.
impl PostgresHandles {
    /// Runs one §8 PostgreSQL Store compaction on this Store's session.
    ///
    /// The call takes the Store's exclusive intent (a session advisory key)
    /// through cleanup, marks at `G`, and on the rebuild path copies the two
    /// payload tables, swaps them in one short transaction at `G + 1`, and
    /// deletes only the persisted dead set. The caller keeps its session; the
    /// Store is usable at `G + 1` from the swap on.
    pub fn compact(&self, request: &CompactRequest) -> HistoryResult<CompactReceipt> {
        self.compact_observed(request, &mut |_| {})
    }

    /// [`Self::compact`], telling `on_phase` each phase as it starts (`mark`,
    /// `build`, `swap`, `cleanup`). The observer changes nothing about the
    /// run; `store.status` stays the record another process reads.
    pub fn compact_observed(
        &self,
        request: &CompactRequest,
        on_phase: &mut dyn FnMut(&'static str),
    ) -> HistoryResult<CompactReceipt> {
        self.compact_with_release_status(request, on_phase)
            .map_err(PostgresCompactError::into_history)
    }

    /// Compacts the Store and reports the installed generation and operation
    /// ID if the final intent release fails after storage changes have settled.
    pub fn compact_with_release_status(
        &self,
        request: &CompactRequest,
        on_phase: &mut dyn FnMut(&'static str),
    ) -> Result<CompactReceipt, PostgresCompactError> {
        let mut on_progress = |phase: &'static str, bytes: Option<(u64, u64)>| {
            if bytes.is_none() {
                on_phase(phase);
            }
        };
        let mut metrics = RunMetrics::start(Some(0), &mut on_progress);
        let result = self.compact_measured(request, &mut metrics);
        let installed = match &result {
            Err(PostgresCompactError::Release { generation, .. }) => Some(*generation),
            _ => None,
        };
        metrics.finish(
            result.as_ref().map_err(PostgresCompactError::history),
            installed,
        );
        result
    }

    /// The measured body of [`Self::compact`]; `metrics` observes it.
    pub(crate) fn compact_measured(
        &self,
        request: &CompactRequest,
        metrics: &mut RunMetrics,
    ) -> Result<CompactReceipt, PostgresCompactError> {
        if request.stopped() {
            metrics.begin_phase(CompactPhase::PostgresMark);
            metrics.end_phase();
            return Err(HistoryError::Stopped.into());
        }
        let session = self.storage.session.clone();
        let schema = session.settings.schema.clone();
        // AC-44: a restricted role is refused before the intent, the mark and
        // the scratch schema; the missing privilege is named, never a raw
        // `42501` from whichever statement happened to run first.
        if let Some(missing) = compaction_missing(&session)? {
            return Err(HistoryError::Unsupported(missing).into());
        }
        standby_precheck(&session, &request.op_id)?;
        // §5: an unfinished Init or merge holds the Store; a compaction must
        // refuse rather than wipe its working rows in Phase C.
        if unfinished_work(&session, &schema)? {
            return Err(HistoryError::Busy.into());
        }
        // §8 lost `COMMIT`: a recorded owner that no longer holds the
        // exclusive Store key may have lost its COMMIT reply. Resolve it on a
        // second connection before the key is taken; a recorded owner that
        // still holds the key is a live compaction and stays the claim's
        // `Busy`, never terminated.
        resolve_lost_commit(&self.history, &session, &schema)?;
        // Spec 5.1/§9: the exclusive Store key is taken before the leftover op
        // is judged, so two compactions can never settle the same `gc_op` at
        // once, and a live owner is never terminated off-key.
        let claim = self.history.claim_store_exclusive()?;
        // Read under the key: a swap that committed before the claim is
        // authoritative, and this session's fence must use that generation.
        let generation = read_generation(&session, &schema)?;
        session.incarnation.store(
            u64::try_from(generation).unwrap_or(0),
            std::sync::atomic::Ordering::SeqCst,
        );
        metrics.generation_before = u64::try_from(generation).unwrap_or(0);
        if let Some(receipt) = settle_leftover(&session, &schema, metrics)? {
            return Ok(receipt);
        }
        let intent = GcIntent::operation(
            request.op_id,
            GcIntentKind::Compaction,
            GcScopeKind::Store,
            self.history.catalog_id.as_slice().to_vec(),
        )
        .owned(
            request.owner_runtime.as_deref(),
            request.owner_boot.as_deref(),
        )
        .with_phase(Some("mark"));
        // The registration takes its own level of the same key; dropping the
        // claim then leaves exactly that level held until `gc_release`.
        self.history.gc_register(&intent)?;
        drop(claim);
        let standby_refused = Cell::new(false);
        let receipt = match round(self, &session, &schema, request, metrics, &standby_refused) {
            Ok(receipt) => receipt,
            Err(error) => {
                if standby_refused.get() {
                    // Clearing either record would write WAL and wait on
                    // this same quorum. Close the writer to give back its keys
                    // and leave the records for a later explicit recovery.
                    let _ = session.decided_turn(|turn| {
                        turn.abandon_operation(&request.op_id);
                        Ok(())
                    });
                } else {
                    let _ = self.history.gc_release(&request.op_id);
                }
                return Err(error.into());
            }
        };
        release_completed(&session, request.op_id, receipt.generation_after)?;
        metrics.end_phase();
        if receipt.path == CompactPath::Rebuild {
            stop(
                request,
                CompactFailpoint::PostgresAfterCleanup,
                &session,
                &schema,
                "cleanup",
            )?;
        }
        Ok(receipt)
    }
}
