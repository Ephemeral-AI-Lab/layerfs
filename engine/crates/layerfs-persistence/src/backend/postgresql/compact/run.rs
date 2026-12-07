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
use crate::backend::postgresql::acquisition::PostgresAcquisition;
use crate::backend::postgresql::server::access::compaction_missing;
use crate::backend::postgresql::session::connection::Session;
use crate::backend::seam::Param;
use crate::gc::admission::intents::{advisory_key, OwnerView};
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
use layerfs_history::CatalogId;
use layerfs_history::HistoryCatalog;
use layerfs_storage::port::acquisition::{Acquisition, AcquisitionError, Owner};
use layerfs_storage::port::PersistenceError;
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

fn pg_table_exists(
    tx: &crate::backend::postgresql::session::transaction::Transaction<'_>,
    schema: &str,
    table: &str,
) -> HistoryResult<bool> {
    let name = format!("{schema}.{table}");
    let rows = tx.query(
        "SELECT (to_regclass($1) IS NOT NULL)::int",
        vec![Param::Text(name)],
    )?;
    Ok(rows
        .first()
        .map(|row| row.get::<i64>(0))
        .transpose()?
        .unwrap_or(0)
        != 0)
}

fn pg_acquisition_error(error: AcquisitionError) -> HistoryError {
    match error {
        AcquisitionError::Persistence(PersistenceError::Busy) => HistoryError::Busy,
        AcquisitionError::Persistence(PersistenceError::Uncertain) => HistoryError::UnknownOutcome,
        _ => HistoryError::Integrity("acquisition cleanup"),
    }
}

/// Inspects working tables (`merge_*` and `init_*`) before compaction admission:
/// live working rows refuse `BusyWorkingRows`; abandoned `init_*` rows left by
/// dead owners (verified via advisory lock + `gc_intent` liveness) and their dead
/// `'init'` `gc_intent` rows are discarded cleanly.
pub(crate) fn prepare_working_rows(
    session: &Arc<Session>,
    schema: &str,
    catalog_id: CatalogId,
    acquisition: &PostgresAcquisition,
) -> HistoryResult<()> {
    let self_epoch = acquisition.active_epoch();
    let owners = OwnerView::now();
    let (
        init_ops,
        dead_intents,
        orphan_entries,
        orphan_host_files,
        has_init_op,
        has_init_entry,
        has_init_host_file,
        has_gc_intent,
    ) = stage(session, |tx| {
        for table in ["merge_operation", "merge_record"] {
            if pg_table_exists(tx, schema, table)? {
                let rows = tx.query(
                    &format!("SELECT EXISTS(SELECT 1 FROM {schema}.{table})::int"),
                    Vec::new(),
                )?;
                if rows
                    .first()
                    .map(|row| row.get::<i64>(0))
                    .transpose()?
                    .unwrap_or(0)
                    != 0
                {
                    return Err(HistoryError::BusyWorkingRows(
                            "compaction refused: live working rows remain in merge_operation/merge_record",
                        ));
                }
            }
        }
        let has_init_op = pg_table_exists(tx, schema, "init_operation")?;
        let has_init_entry = pg_table_exists(tx, schema, "init_entry")?;
        let has_init_host_file = pg_table_exists(tx, schema, "init_host_file")?;
        let has_gc_intent = pg_table_exists(tx, schema, "gc_intent")?;
        let mut init_ops: Vec<(i64, i64, Vec<u8>)> = Vec::new();
        if has_init_op {
            let rows = tx.query(
                    &format!(
                        "SELECT operation_id, owner_epoch, stack_id FROM {schema}.init_operation ORDER BY operation_id"
                    ),
                    Vec::new(),
                )?;
            for row in rows {
                init_ops.push((row.get(0)?, row.get(1)?, row.get(2)?));
            }
        }
        struct InitIntentRow {
            op_id: Vec<u8>,
            scope_id: Vec<u8>,
            state: String,
            runtime: Option<String>,
            boot: Option<String>,
        }
        let mut intents: Vec<InitIntentRow> = Vec::new();
        if !init_ops.is_empty() && has_gc_intent {
            let rows = tx.query(
                    &format!(
                        "SELECT op_id, scope_id, state, owner_runtime, owner_boot FROM {schema}.gc_intent \
                         WHERE state <> 'done' AND kind = 'init' AND scope_kind = 'project'"
                    ),
                    Vec::new(),
                )?;
            for row in rows {
                intents.push(InitIntentRow {
                    op_id: row.get(0)?,
                    scope_id: row.get(1)?,
                    state: row.get(2)?,
                    runtime: row.get(3)?,
                    boot: row.get(4)?,
                });
            }
        }
        let mut dead_intents: Vec<(Vec<u8>, i64)> = Vec::new();
        for (_op_id, owner_epoch, stack_id) in &init_ops {
            let epoch = u64::try_from(*owner_epoch)
                .map_err(|_| HistoryError::Integrity("init operation owner epoch"))?;
            if self_epoch != 0 && epoch == self_epoch {
                return Err(HistoryError::BusyWorkingRows(
                        "compaction refused: live working rows remain in init_operation/init_entry/init_host_file",
                    ));
            }
            let mut scope = vec![49u8];
            scope.extend_from_slice(stack_id);
            let key = advisory_key(catalog_id, 2, &scope);
            let locked = tx.query(
                "SELECT pg_try_advisory_xact_lock($1::bigint)::int",
                vec![Param::I64(key)],
            )?;
            if locked
                .first()
                .map(|row| row.get::<i64>(0))
                .transpose()?
                .unwrap_or(0)
                != 1
            {
                return Err(HistoryError::BusyWorkingRows(
                        "compaction refused: live working rows remain in init_operation/init_entry/init_host_file",
                    ));
            }
            for intent in &intents {
                if intent.scope_id != scope {
                    continue;
                }
                if intent.state == "live"
                    && intent.runtime.is_some()
                    && intent.boot.is_some()
                    && !owners.owner_dead(intent.runtime.as_deref(), intent.boot.as_deref(), false)
                {
                    return Err(HistoryError::BusyWorkingRows(
                            "compaction refused: live working rows remain in init_operation/init_entry/init_host_file",
                        ));
                }
                if !dead_intents.iter().any(|(id, _)| id == &intent.op_id) {
                    dead_intents.push((intent.op_id.clone(), key));
                }
            }
        }
        let orphan_entries = if has_init_entry {
            let sql = if has_init_op {
                format!(
                        "SELECT EXISTS(SELECT 1 FROM {schema}.init_entry e WHERE NOT EXISTS (SELECT 1 FROM {schema}.init_operation o WHERE o.operation_id = e.operation_id))::int"
                    )
            } else {
                format!("SELECT EXISTS(SELECT 1 FROM {schema}.init_entry)::int")
            };
            tx.query(&sql, Vec::new())?
                .first()
                .map(|row| row.get::<i64>(0))
                .transpose()?
                .unwrap_or(0)
                != 0
        } else {
            false
        };
        let orphan_host_files = if has_init_host_file {
            let sql = if has_init_op {
                format!(
                        "SELECT EXISTS(SELECT 1 FROM {schema}.init_host_file h WHERE NOT EXISTS (SELECT 1 FROM {schema}.init_operation o WHERE o.operation_id = h.operation_id))::int"
                    )
            } else {
                format!("SELECT EXISTS(SELECT 1 FROM {schema}.init_host_file)::int")
            };
            tx.query(&sql, Vec::new())?
                .first()
                .map(|row| row.get::<i64>(0))
                .transpose()?
                .unwrap_or(0)
                != 0
        } else {
            false
        };
        Ok((
            init_ops,
            dead_intents,
            orphan_entries,
            orphan_host_files,
            has_init_op,
            has_init_entry,
            has_init_host_file,
            has_gc_intent,
        ))
    })?;
    if init_ops.is_empty() && !orphan_entries && !orphan_host_files {
        return Ok(());
    }
    for (op_id, owner_epoch, _) in &init_ops {
        let operation =
            u64::try_from(*op_id).map_err(|_| HistoryError::Integrity("init operation id"))?;
        let epoch = u64::try_from(*owner_epoch)
            .map_err(|_| HistoryError::Integrity("init operation owner epoch"))?;
        let owner = Owner { operation, epoch };
        loop {
            match acquisition.discard_abandoned(owner, 4096) {
                Ok(discarded) if discarded.remaining_rows == 0 => break,
                Ok(_) => {}
                Err(AcquisitionError::Stale) => break,
                Err(error) => return Err(pg_acquisition_error(error)),
            }
        }
    }
    if !dead_intents.is_empty() || orphan_entries || orphan_host_files {
        stage(session, |tx| {
            if orphan_host_files && has_init_host_file {
                let sql = if has_init_op {
                    format!(
                        "DELETE FROM {schema}.init_host_file h WHERE NOT EXISTS (SELECT 1 FROM {schema}.init_operation o WHERE o.operation_id = h.operation_id)"
                    )
                } else {
                    format!("DELETE FROM {schema}.init_host_file")
                };
                tx.query(&sql, Vec::new())?;
            }
            if orphan_entries && has_init_entry {
                let sql = if has_init_op {
                    format!(
                        "DELETE FROM {schema}.init_entry e WHERE NOT EXISTS (SELECT 1 FROM {schema}.init_operation o WHERE o.operation_id = e.operation_id)"
                    )
                } else {
                    format!("DELETE FROM {schema}.init_entry")
                };
                tx.query(&sql, Vec::new())?;
            }
            if has_gc_intent {
                for (intent_op_id, key) in &dead_intents {
                    let locked = tx.query(
                        "SELECT pg_try_advisory_xact_lock($1::bigint)::int",
                        vec![Param::I64(*key)],
                    )?;
                    if locked
                        .first()
                        .map(|row| row.get::<i64>(0))
                        .transpose()?
                        .unwrap_or(0)
                        == 1
                    {
                        tx.query(
                            &format!(
                                "DELETE FROM {schema}.gc_intent WHERE op_id = $1 AND state <> 'done'"
                            ),
                            vec![Param::Bytes(intent_op_id.clone())],
                        )?;
                    }
                }
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// True while the schema holds an Init or merge working row. Admission
/// already refuses a live Init/merge intent; this catches leftover rows of
/// an operation whose intent was lost, which Phase C must not wipe silently.
#[allow(dead_code)]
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
        // §5: discard abandoned init_* working rows left by dead owners,
        // and refuse any live init/merge working rows with an explicit message.
        prepare_working_rows(
            &session,
            &schema,
            self.history.catalog_id,
            &self.acquisition,
        )?;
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
