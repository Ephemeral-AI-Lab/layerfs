//! §10 install fence, directory sync, atomic rename and §9 residue settling.

use super::build::table_present;
use super::op::artifact_paths;
use super::op::hex;
use super::op::matching_scratch;
use super::op::op_path;
use super::op::op_temporary_path;
use super::op::projected_phase;
use super::op::remove_op_record;
use super::op::stop_at;
use super::op::RunOp;
use super::receipt::receipt;
use super::types::db_error;
use super::types::io_error;
use super::types::MarkTuple;
use super::verify::file_tuple;
use super::verify::open_immutable;
use crate::backend::seam::Param;
use crate::backend::sqlite::acquisition::AcquisitionProvider;
use crate::backend::sqlite::lane::writer_admission::Writer;
use crate::backend::sqlite::lifecycle::seal::SealedFacts;
use crate::backend::sqlite::session::connection::Session;
use crate::gc::admission::intents::OwnerView;
use crate::gc::compact::CompactFailpoint;
use crate::gc::compact::CompactPath;
use crate::gc::compact::CompactReceipt;
use crate::gc::compact::CompactRequest;
use crate::gc::compact::CompactResidue;
use crate::gc::compact::OwnerLiveness;
use crate::gc::metrics::RunMetrics;
use layerfs_history::error::HistoryError;
use layerfs_history::error::HistoryResult;
use layerfs_history::error::OpConflict;
use layerfs_history::records::GcIntentKind;
use layerfs_history::records::GcScopeKind;
use layerfs_history::HistoryCatalog;
use layerfs_storage::port::acquisition::{Acquisition, AcquisitionError, Owner};
use layerfs_storage::port::PersistenceError;
use rusqlite::params;
use rusqlite::Connection;
use rusqlite::OpenFlags;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;

pub(crate) fn source_state(store: &Path) -> HistoryResult<(u64, SystemTime, u32)> {
    let metadata = std::fs::metadata(store).map_err(io_error)?;
    let modified = metadata.modified().map_err(io_error)?;
    let mut file = std::fs::File::open(store).map_err(io_error)?;
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut header = [0u8; 4];
    file.seek(SeekFrom::Start(24)).map_err(io_error)?;
    file.read_exact(&mut header).map_err(io_error)?;
    Ok((metadata.len(), modified, u32::from_be_bytes(header)))
}

/// True when one live or staged file carries a `-wal`, `-shm`, `-journal` or
/// multi-database super-journal (§7 step 7).
pub(crate) fn sidecar_present(path: &Path) -> Option<PathBuf> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        let sidecar = PathBuf::from(sidecar);
        if std::fs::symlink_metadata(&sidecar).is_ok() {
            return Some(sidecar);
        }
    }
    let name = path.file_name().map_or_else(
        || path.as_os_str().to_os_string(),
        |name| name.to_os_string(),
    );
    let mut prefix = name;
    prefix.push("-mj");
    let prefix = prefix.to_string_lossy().into_owned();
    if let Some(parent) = path.parent() {
        if let Ok(entries) = std::fs::read_dir(parent) {
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().starts_with(&prefix) {
                    return Some(entry.path());
                }
            }
        }
    }
    None
}

/// §7 step 7's fence before the rename: no sidecar, the same `G`, the same
/// catalog identity and the sealed `(size, mtime, change counter)`.
pub(crate) fn install_fence(
    facts: &SealedFacts,
    target: &Path,
    tuple: &MarkTuple,
) -> HistoryResult<()> {
    // §7 step 7: the path must still name the sealed file, so the rename
    // cannot install over a different Store. This is the sealed-state fence,
    // not the §10 session fence: the writer lane is held across seal and
    // rename, so a changed identity is a `Conflict` with no writes;
    // `StaleStore` is for a session that opens or transacts after the install.
    if let Some(sealed) = facts.identity {
        match sealed.names(&facts.path) {
            Ok(true) => {}
            Ok(false) => {
                return Err(HistoryError::Conflict("the sealed Store identity changed"));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(HistoryError::Conflict("the sealed Store identity changed"));
            }
            Err(_) => return Err(HistoryError::Integrity("Store identity at install")),
        }
    }
    for path in [facts.path.as_path(), target] {
        if sidecar_present(path).is_some() {
            return Err(HistoryError::Conflict("Store sidecar at install"));
        }
    }
    let connection = open_immutable(&facts.path)?;
    let current = file_tuple(&connection)?;
    connection.close().map_err(|(_, error)| db_error(error))?;
    if &current != tuple {
        return Err(HistoryError::Conflict("the sealed Store changed"));
    }
    let (bytes, modified, change_counter) = source_state(&facts.path)?;
    if bytes != facts.bytes || modified != facts.modified || change_counter != facts.change_counter
    {
        return Err(HistoryError::Conflict("the sealed Store changed"));
    }
    Ok(())
}

/// §7 step 7: `chmod 0600` and `sync_all` before the rename.
pub(crate) fn prepare_target(target: &Path) -> HistoryResult<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(target, std::fs::Permissions::from_mode(0o600))
            .map_err(io_error)?;
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(target)
        .map_err(io_error)?;
    file.sync_all().map_err(io_error)?;
    Ok(())
}

pub(crate) fn sync_directory(store: &Path) -> HistoryResult<()> {
    if let Some(parent) = store.parent() {
        let directory = std::fs::File::open(parent).map_err(io_error)?;
        directory.sync_all().map_err(io_error)?;
    }
    Ok(())
}

fn file_name_of(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// Removes the legacy fixed artifact set and the new scratch of this catalog
/// (only `only_op`'s when given) and reports only what remains, so a
/// successful settle has a zero residue (§11). A non-regular entry matching
/// the new scratch pattern is never removed or followed: it is reported as
/// residue so the caller refuses rather than claims a clean settle. An error
/// enumerating new scratch refuses before anything is removed.
pub(crate) fn clear_artifacts(
    store: &Path,
    catalog_id: &[u8],
    only_op: Option<&[u8; 16]>,
) -> HistoryResult<CompactResidue> {
    let matches = matching_scratch(store, catalog_id, only_op).map_err(io_error)?;
    let mut bytes = 0u64;
    let mut left = Vec::new();
    for path in artifact_paths(store) {
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if std::fs::remove_file(&path).is_err() && std::fs::symlink_metadata(&path).is_ok() {
            // §11: residue is what the settle left behind. An artifact that
            // was removed is not residue, so its bytes are not counted.
            bytes = bytes.saturating_add(metadata.len());
            left.push(file_name_of(&path));
        }
    }
    for entry in matches {
        if entry.regular {
            if std::fs::remove_file(&entry.path).is_err()
                && std::fs::symlink_metadata(&entry.path).is_ok()
            {
                if let Ok(metadata) = std::fs::symlink_metadata(&entry.path) {
                    bytes = bytes.saturating_add(metadata.len());
                }
                left.push(file_name_of(&entry.path));
            }
        } else {
            left.push(file_name_of(&entry.path));
        }
    }
    Ok(CompactResidue {
        bytes,
        artifacts: left,
        reason: None,
    })
}

/// Settles one run (§9, §11): owned scratch and legacy artifacts are removed
/// first, then the admission intent and transient `kept_node` rows are
/// cleared from the installed Store, and the marker is removed last. The
/// marker keeps `phase=compact` throughout; only `returned` can be rewritten.
pub(crate) fn settle(
    store: &Path,
    request: &CompactRequest,
    op: &RunOp,
) -> HistoryResult<CompactResidue> {
    let mut residue = clear_artifacts(store, &op.tuple.catalog_id, Some(&op.op_id))?;
    // §9: the marker settles only after the owned scratch is gone. A crash
    // here leaves the installed `G + 1` and the record for the next run.
    stop_at(request, CompactFailpoint::DuringSettle)?;
    let record_path = op_path(store);
    // §10: this is a write to the installed Store, so it takes the writers'
    // lane like every other. An admitted writer waits at most 1 s when it
    // begins: if this transaction ran beside it, that writer could fail
    // `Busy`. The run let
    // go of its own hold after the rename, so this one queues behind whoever
    // took the lane since. A lane that cannot be taken leaves the record for
    // the next run, like a Store that could not be cleared.
    let settled = match Writer::acquire(store) {
        Ok(writer) => {
            let cleared = clear_installed_mark(store, &op.op_id);
            writer.release().is_ok() && cleared
        }
        Err(_) => false,
    };
    // §9/§11: the record settles only after the whole artifact set is gone. A
    // residue `clear_artifacts` could not remove keeps it, so the next run
    // adopts the recorded leftover instead of refusing the staged name as an
    // unrecorded `Exists`; `abort_before_install` gates the same way.
    if settled && residue.artifacts.is_empty() {
        // §9: the record is removed only while it still names this run's
        // operation, never one another run wrote in the window where this run
        // no longer holds the writer lane.
        if remove_op_record(store, &op.op_id).is_err() {
            if let Ok(metadata) = std::fs::symlink_metadata(&record_path) {
                residue.bytes = residue.bytes.saturating_add(metadata.len());
                residue.artifacts.push(file_name_of(&record_path));
            }
        }
    }
    if !settled {
        // The op record stays the next run's recovery breadcrumb (§9).
        residue.artifacts.push(file_name_of(&record_path));
    }
    let _ = sync_directory(store);
    if !residue.artifacts.is_empty() && residue.reason.is_none() {
        residue.reason = Some("the artifact set could not be removed".to_owned());
    }
    Ok(residue)
}

/// Clears the installed Store's admission intent and the transient §6.1
/// `kept_node` rows in one raw transaction. After the seal the run holds no
/// session, so this is the only handle on the Store. The caller holds the
/// writer lane: the run's own before the rename, a fresh hold in [`settle`]
/// after it. A busy Store keeps the op record for the next run instead.
pub(crate) fn clear_installed_mark(store: &Path, op_id: &[u8; 16]) -> bool {
    let Ok(connection) = Connection::open_with_flags(
        store,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return false;
    };
    // No busy handler (#776 C4): the caller holds the lane, so a writer that
    // follows the rules is not here; anything else is an exact `Busy`.
    if connection.busy_timeout(std::time::Duration::ZERO).is_err() {
        return false;
    }
    let cleared = connection
        .execute_batch(&format!(
            "BEGIN IMMEDIATE;DELETE FROM gc_intent WHERE op_id=x'{}';DELETE FROM kept_node;COMMIT;",
            hex(op_id)
        ))
        .is_ok();
    if !cleared {
        let _ = connection.execute_batch("ROLLBACK;");
    }
    let closed = connection.close().is_ok();
    cleared && closed
}

/// Removes the §6.3 visited scratch a `none` path created: the file and any
/// journal SQLite might have left. `none` replies only after it is gone, so it
/// leaves no residue (§6.3, §9).
pub(crate) fn remove_scratch(scratch: &Path) -> HistoryResult<()> {
    let _ = std::fs::remove_file(scratch);
    for suffix in ["-journal", "-wal", "-shm"] {
        let mut sidecar = scratch.as_os_str().to_os_string();
        sidecar.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(sidecar));
    }
    if std::fs::symlink_metadata(scratch).is_ok() {
        return Err(HistoryError::Integrity(
            "the none path could not remove its visited scratch",
        ));
    }
    Ok(())
}

/// Drops every artifact and the op record after a definite failure before the
/// rename; the live Store is unchanged apart from the seal's checkpoint, the
/// released admission intent and the cleared `kept_node` closure the committed
/// mark left (§8/§9). `op_id` names this run's operation; `release_intent`
/// says whether a committed admission intent is still there to release (the
/// pre-seal abort does; the rolled-back `none` mark and the already-released
/// failure before the seal do not).
///
/// The artifacts go first: when the build failed because the disk is full,
/// the fresh file is what fills it, and the release is a write transaction on
/// the live Store that needs a few free pages. Releasing first left the intent
/// live on a full disk, and every mount, Init, merge and removal answered
/// `BusyOp` until a later compaction settled it.
pub(crate) fn abort_before_install(
    store: &Path,
    catalog_id: &[u8],
    op_id: &[u8; 16],
    release_intent: bool,
) {
    let Ok(residue) = clear_artifacts(store, catalog_id, Some(op_id)) else {
        // Scratch could not be enumerated: keep the op record as the next
        // run's recovery breadcrumb rather than settling over unknown files.
        let _ = sync_directory(store);
        return;
    };
    let released = !release_intent || clear_installed_mark(store, op_id);
    if residue.artifacts.is_empty() && released {
        // §9: only this run's record is removed, never one another run wrote.
        let _ = remove_op_record(store, op_id);
    }
    let _ = sync_directory(store);
}

/// Releases the admission intent and the transient §6.1 `kept_node` closure of
/// a definite failure before the seal, then removes the artifact set and the op
/// record. When the release itself fails the op record is kept as the next
/// run's recovery breadcrumb (§9): deleting it would leave a live intent that
/// no later call could settle.
pub(crate) fn abort_run(
    history: &crate::HistoryProvider,
    store: &Path,
    catalog_id: &[u8],
    op_id: &[u8; 16],
) {
    if history.gc_release(op_id).is_ok() {
        // The committed mark's closure is transient state: no abort may leave
        // it behind for a later run to mistake for a mark.
        let _ = history.clear_kept_node();
        abort_before_install(store, catalog_id, op_id, false);
    }
}

/// Reclaims orphaned new scratch of THIS catalog when no marker names a run
/// (such as scratch left after an older build settled a compatible record).
/// Only exact regular-file matches and their sidecars are removed; a matching
/// symlink, directory or other non-regular entry refuses before any removal.
fn reclaim_unrecorded_scratch(store: &Path, catalog_id: &[u8]) -> HistoryResult<()> {
    let matches = matching_scratch(store, catalog_id, None).map_err(io_error)?;
    if matches.iter().any(|entry| !entry.regular) {
        return Err(HistoryError::Integrity(
            "compaction scratch is not a regular file",
        ));
    }
    let mut removed = false;
    for entry in &matches {
        std::fs::remove_file(&entry.path).map_err(io_error)?;
        removed = true;
    }
    if removed {
        sync_directory(store)?;
    }
    Ok(())
}

/// Judges and removes a leftover an earlier run recorded (§9): its scratch and
/// legacy artifact set and the admission intent it took. The caller already
/// holds the writer lane, so a leftover owner is gone.
///
/// `None` means there was nothing to resume (or the leftover was at `G`, so the
/// caller decides on the still-live Store). `Some` is the installed `G + 1`
/// outcome the record kept: the rename installed the build and only its settle
/// was lost, so the original §11 report is answered from the record instead of
/// re-running the §3 decision on the already rebuilt Store.
pub(crate) fn settle_leftover(
    history: &crate::HistoryProvider,
    store: &Path,
    generation: u64,
    metrics: &mut RunMetrics,
    owner_live: Option<OwnerLiveness>,
    catalog_id: &[u8],
) -> HistoryResult<Option<CompactReceipt>> {
    let record_path = op_path(store);
    let marker_meta = std::fs::symlink_metadata(&record_path);
    if let Ok(meta) = &marker_meta {
        // Never open or follow a non-regular marker (symlink, directory, fifo).
        if !meta.file_type().is_file() {
            return Err(HistoryError::Integrity(
                "compaction record is not a regular file",
            ));
        }
    }
    let Some(op) = RunOp::read(store) else {
        if marker_meta.is_ok() {
            // A regular `.compact-op` that cannot be decoded as v1 (malformed
            // text or another version) is never overwritten at admission.
            return Err(HistoryError::Integrity("unreadable compaction record"));
        }
        // Unrecorded legacy fixed names (except `.compact-op.tmp`) are `Exists`
        // refusals and are never deleted.
        let incomplete = op_temporary_path(store);
        let unrecorded = artifact_paths(store)
            .into_iter()
            .filter(|path| path != &incomplete)
            .any(|path| std::fs::symlink_metadata(&path).is_ok());
        if unrecorded {
            return Err(HistoryError::Exists("unrecorded compaction artifact"));
        }
        let tmp_regular = match std::fs::symlink_metadata(&incomplete) {
            Ok(meta) if !meta.file_type().is_file() => {
                return Err(HistoryError::Integrity(
                    "compaction temporary record is not a regular file",
                ));
            }
            Ok(_) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(io_error(error)),
        };
        reclaim_unrecorded_scratch(store, catalog_id)?;
        if tmp_regular {
            std::fs::remove_file(&incomplete).map_err(io_error)?;
            sync_directory(store)?;
        }
        return Ok(None);
    };
    // §9: the record names `G`. A Store still at `G` was never installed, so
    // its artifact set is removed and the run is settled. At `G+1` (or a
    // Store that advanced further past an older record) the rename installed a
    // rebuild, so only the record and the intent it kept remain. A record from
    // a *later* generation does not describe this Store, so nothing it names is
    // deleted.
    let current =
        i64::try_from(generation).map_err(|_| HistoryError::Integrity("Store generation"))?;
    if op.generation > current {
        return Err(HistoryError::Integrity("compaction record generation"));
    }
    // §9: a leftover is adopted only when its owner is gone. The run releases
    // the writer lane before its `cleanup` settle, so a second call can hold
    // the lane while the first run still owns this record; adopting it would
    // release the first run's intent and clear its `kept_node` closure, its
    // artifacts and the record itself. A provably live owner keeps its state
    // and the caller reports it busy.
    if op.owner_provably_live(owner_live) {
        // §10: the refusal names what holds the Store. A plain `Busy` would
        // carry an empty detail; the record already knows the entity, its
        // phase and its operation identity.
        return Err(HistoryError::BusyOp(Box::new(OpConflict::new(
            GcIntentKind::Compaction,
            GcScopeKind::Store,
            "store",
            Some(projected_phase(&op.phase)),
            hex(&op.op_id),
            false,
        ))));
    }
    // Adopt the recorded owner's admission intent before its artifact is gone,
    // and clear the transient §6.1 `kept_node` closure its mark left: the
    // installed Store carries a copy of it, and a pre-install leftover carries
    // the committed mark's rows in the live Store.
    history.gc_release(&op.op_id)?;
    history.clear_kept_node()?;
    let residue = clear_artifacts(store, catalog_id, None)?;
    if !residue.artifacts.is_empty() {
        return Err(HistoryError::Integrity(
            "recorded compaction artifact could not be removed",
        ));
    }
    // §9: the record is this run's to remove only while it still names the
    // operation just adopted.
    remove_op_record(store, &op.op_id)?;
    sync_directory(store)?;
    metrics.leftover_settled = true;
    // §9: `G + 1` means the rename installed the build. The record's own §11
    // totals answer the original outcome, so a resumed install reports the
    // same `Rebuild` report the interrupted run would have. A record written
    // before the totals were kept falls back to the pre-install resume: the
    // caller decides on the installed Store.
    let generation_before = u64::try_from(op.generation).unwrap_or(0);
    if generation == generation_before.saturating_add(1) {
        if let Some(installed) = op.installed {
            return Ok(Some(receipt(
                CompactPath::Rebuild,
                generation_before,
                generation,
                installed.dead_bytes,
                installed.logical_discarded,
                installed.backend_reusable,
                installed.physical_shrink,
                installed.kept_waste,
                installed.peak_temp,
                CompactResidue::default(),
                installed.total_stored,
                u64::try_from(op.tuple.history_rows).unwrap_or(0),
            )));
        }
    }
    Ok(None)
}

fn acquisition_error(error: AcquisitionError) -> HistoryError {
    match error {
        AcquisitionError::Persistence(PersistenceError::Busy) => HistoryError::Busy,
        AcquisitionError::Persistence(PersistenceError::Uncertain) => HistoryError::UnknownOutcome,
        _ => HistoryError::Integrity("acquisition cleanup"),
    }
}

/// Checks working tables (`merge_*` and `init_*`) and the legacy `gc_op` row
/// before compaction admission, and reads this run's 16-byte scratch nonce
/// once on the admitted read-only connection: live working rows refuse
/// `BusyWorkingRows`, an existing `gc_op` row (`id=1`) refuses `Busy` before
/// any abandoned Init row is discarded, and abandoned `init_*` rows left by
/// dead owners are discarded cleanly.
pub(crate) fn prepare_working_rows(
    session: &std::sync::Arc<Session>,
    acquisition: &AcquisitionProvider,
) -> HistoryResult<[u8; 16]> {
    if std::fs::symlink_metadata(&session.path).is_err() {
        return Ok([0u8; 16]);
    }
    let (connection, writer) = session.admitted_read_only()?;
    if let Some(writer) = writer {
        writer.release().map_err(|_| HistoryError::UnknownOutcome)?;
    }
    let nonce: [u8; 16] = connection
        .query_row("SELECT randomblob(16)", params![], |row| {
            row.get::<_, Vec<u8>>(0)
        })
        .map_err(db_error)?
        .try_into()
        .map_err(|_| HistoryError::Integrity("compaction nonce"))?;
    if table_present(&connection, "gc_op")? {
        let legacy: i64 = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM gc_op WHERE id=1)",
                params![],
                |row| row.get(0),
            )
            .map_err(db_error)?;
        if legacy != 0 {
            let _ = connection.close();
            return Err(HistoryError::Busy);
        }
    }
    let _ = connection.execute_batch("PRAGMA query_only=ON");
    for table in ["merge_operation", "merge_record"] {
        if table_present(&connection, table)? {
            let count: i64 = connection
                .query_row(&format!("SELECT count(*) FROM {table}"), params![], |row| {
                    row.get(0)
                })
                .map_err(db_error)?;
            if count > 0 {
                let _ = connection.close();
                return Err(HistoryError::BusyWorkingRows(
                    "compaction refused: live working rows remain in merge_operation/merge_record",
                ));
            }
        }
    }
    let has_init_op = table_present(&connection, "init_operation")?;
    let has_init_entry = table_present(&connection, "init_entry")?;
    let has_init_host_file = table_present(&connection, "init_host_file")?;
    let mut init_ops: Vec<(i64, i64, Vec<u8>)> = Vec::new();
    if has_init_op {
        let mut stmt = connection
            .prepare("SELECT operation_id, owner_epoch, stack_id FROM init_operation ORDER BY operation_id")
            .map_err(db_error)?;
        let rows = stmt
            .query_map(params![], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .map_err(db_error)?;
        for row in rows {
            init_ops.push(row.map_err(db_error)?);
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
    let has_gc_intent = !init_ops.is_empty() && table_present(&connection, "gc_intent")?;
    if has_gc_intent {
        let mut stmt = connection
            .prepare(
                "SELECT op_id, scope_id, state, owner_runtime, owner_boot FROM gc_intent \
                 WHERE state <> 'done' AND kind = 'init' AND scope_kind = 'project'",
            )
            .map_err(db_error)?;
        let rows = stmt
            .query_map(params![], |row| {
                Ok(InitIntentRow {
                    op_id: row.get(0)?,
                    scope_id: row.get(1)?,
                    state: row.get(2)?,
                    runtime: row.get(3)?,
                    boot: row.get(4)?,
                })
            })
            .map_err(db_error)?;
        for row in rows {
            intents.push(row.map_err(db_error)?);
        }
    }
    let orphan_entries = if has_init_entry {
        let sql = if has_init_op {
            "SELECT count(*) FROM init_entry WHERE NOT EXISTS (SELECT 1 FROM init_operation o WHERE o.operation_id = init_entry.operation_id)"
        } else {
            "SELECT count(*) FROM init_entry"
        };
        connection
            .query_row(sql, params![], |row| row.get::<_, i64>(0))
            .map_err(db_error)?
            > 0
    } else {
        false
    };
    let orphan_host_files = if has_init_host_file {
        let sql = if has_init_op {
            "SELECT count(*) FROM init_host_file WHERE NOT EXISTS (SELECT 1 FROM init_operation o WHERE o.operation_id = init_host_file.operation_id)"
        } else {
            "SELECT count(*) FROM init_host_file"
        };
        connection
            .query_row(sql, params![], |row| row.get::<_, i64>(0))
            .map_err(db_error)?
            > 0
    } else {
        false
    };
    let _ = connection.close();
    if init_ops.is_empty() && !orphan_entries && !orphan_host_files {
        return Ok(nonce);
    }
    let self_epoch = acquisition.active_epoch();
    let owners = OwnerView::now();
    let mut dead_intent_ops: Vec<Vec<u8>> = Vec::new();
    for (_op_id, owner_epoch, stack_id) in &init_ops {
        let Ok(epoch) = u64::try_from(*owner_epoch) else {
            return Err(HistoryError::Integrity("init operation owner epoch"));
        };
        if self_epoch != 0 && epoch == self_epoch {
            return Err(HistoryError::BusyWorkingRows(
                "compaction refused: live working rows remain in init_operation/init_entry/init_host_file",
            ));
        }
        let mut scope = vec![49u8];
        scope.extend_from_slice(stack_id);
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
            if !dead_intent_ops.contains(&intent.op_id) {
                dead_intent_ops.push(intent.op_id.clone());
            }
        }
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
                Err(error) => return Err(acquisition_error(error)),
            }
        }
    }
    if !dead_intent_ops.is_empty() || orphan_entries || orphan_host_files {
        session
            .run::<_, crate::backend::error::BackendError>(true, |tx| {
                if orphan_host_files && has_init_host_file {
                    let sql = if has_init_op {
                        "DELETE FROM init_host_file WHERE NOT EXISTS (SELECT 1 FROM init_operation o WHERE o.operation_id = init_host_file.operation_id)"
                    } else {
                        "DELETE FROM init_host_file"
                    };
                    tx.query(sql, Vec::new())?;
                }
                if orphan_entries && has_init_entry {
                    let sql = if has_init_op {
                        "DELETE FROM init_entry WHERE NOT EXISTS (SELECT 1 FROM init_operation o WHERE o.operation_id = init_entry.operation_id)"
                    } else {
                        "DELETE FROM init_entry"
                    };
                    tx.query(sql, Vec::new())?;
                }
                if has_gc_intent {
                    for intent_op in &dead_intent_ops {
                        tx.query(
                            "DELETE FROM gc_intent WHERE op_id = ?1 AND state <> 'done'",
                            vec![Param::Bytes(intent_op.clone())],
                        )?;
                    }
                }
                Ok(())
            })
            .map_err(HistoryError::from)?;
    }
    Ok(nonce)
}

/// A writer held across the seal, install and settle, released on every exit.
pub(crate) struct WriterGuard(Option<Writer>);

impl WriterGuard {
    pub(crate) fn new(writer: Writer) -> Self {
        Self(Some(writer))
    }

    pub(crate) fn take(&mut self) -> Writer {
        self.0.take().expect("a compaction holds its writer")
    }

    pub(crate) fn put(&mut self, writer: Writer) {
        self.0 = Some(writer);
    }

    pub(crate) fn release(&mut self) -> HistoryResult<()> {
        match self.0.take() {
            Some(writer) => writer.release().map_err(|_| HistoryError::UnknownOutcome),
            None => Ok(()),
        }
    }
}

impl Drop for WriterGuard {
    fn drop(&mut self) {
        if let Some(writer) = self.0.take() {
            let _ = writer.release();
        }
    }
}
