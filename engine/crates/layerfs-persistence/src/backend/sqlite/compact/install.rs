//! §10 install fence, directory sync, atomic rename and §9 residue settling.

use super::build::table_present;
use super::op::{
    artifact_paths, hex, op_path, op_temporary_path, remove_op_record, sidecars, stop_at,
    with_suffix, InstalledReport, RunOp,
};
use super::types::{db_error, io_error, MarkTuple};
use super::verify::{file_tuple, open_immutable};
use crate::backend::seam::Param;
use crate::backend::sqlite::acquisition::AcquisitionProvider;
use crate::backend::sqlite::lane::writer_admission::Writer;
use crate::backend::sqlite::lifecycle::seal::SealedFacts;
use crate::backend::sqlite::session::connection::Session;
use crate::gc::admission::intents::OwnerView;
use crate::gc::compact::{
    receipt, CompactFailpoint, CompactPath, CompactReceipt, CompactRequest, CompactResidue,
    OwnerLiveness, ReceiptFacts,
};
use crate::gc::metrics::RunMetrics;
use layerfs_history::error::{HistoryError, HistoryResult, OpConflict};
use layerfs_history::records::{GcIntentKind, GcScopeKind};
use layerfs_history::HistoryCatalog;
use layerfs_storage::port::acquisition::{Acquisition, AcquisitionError, Owner};
use layerfs_storage::port::PersistenceError;
use rusqlite::{params, Connection, OpenFlags};
use std::path::{Path, PathBuf};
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
    for sidecar in sidecars(path) {
        if std::fs::symlink_metadata(&sidecar).is_ok() {
            return Some(sidecar);
        }
    }
    let prefix = with_suffix(path, "-mj");
    let prefix = prefix.file_name()?.as_encoded_bytes();
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::read_dir(parent)
        .ok()?
        .flatten()
        .find(|entry| entry.file_name().as_encoded_bytes().starts_with(prefix))
        .map(|entry| entry.path())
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

/// Sync the same inode that was reserved, even if the pathname changed.
pub(crate) fn prepare_target(file: &std::fs::File) -> HistoryResult<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(io_error)?;
    }
    file.sync_all().map_err(io_error)
}

#[cfg(unix)]
pub(crate) fn still_reserved(file: &std::fs::File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let (Ok(held), Ok(now)) = (file.metadata(), std::fs::symlink_metadata(path)) else {
        return false;
    };
    now.is_file() && held.dev() == now.dev() && held.ino() == now.ino()
}

pub(crate) fn sync_directory(store: &Path) -> HistoryResult<()> {
    let parent = store
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::File::open(parent)
        .and_then(|file| file.sync_all())
        .map_err(io_error)
}

fn metadata(path: &Path) -> HistoryResult<Option<std::fs::Metadata>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_error(e)),
    }
}

fn residue_at(residue: &mut CompactResidue, path: &Path, bytes: u64) {
    residue.bytes = residue.bytes.saturating_add(bytes);
    residue.artifacts.push(
        path.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
    );
}

/// Inspect the whole set before deleting any entry. A legacy fixed name
/// requires a record. New names are reserved for this Store, even when an
/// older engine settled the record without recognizing the new scratch.
fn clear_artifacts(
    store: &Path,
    catalog_id: &[u8],
    only_op: Option<&[u8; 16]>,
    recorded: bool,
) -> HistoryResult<CompactResidue> {
    let (legacy, scratch) = artifact_paths(store, catalog_id, only_op)?;
    let temporary = op_temporary_path(store);
    let mut entries = Vec::new();
    for path in legacy {
        if path == temporary {
            continue;
        }
        if let Some(meta) = metadata(&path)? {
            if !recorded {
                return Err(HistoryError::Exists("unrecorded compaction artifact"));
            }
            entries.push((path, meta));
        }
    }
    for path in std::iter::once(temporary.clone()).chain(scratch) {
        if let Some(meta) = metadata(&path)? {
            if !meta.is_file() {
                return Err(HistoryError::Integrity(if path == temporary {
                    "compaction temporary record is not a regular file"
                } else {
                    "compaction scratch is not a regular file"
                }));
            }
            entries.push((path, meta));
        }
    }
    let dirty = !entries.is_empty();
    let mut residue = CompactResidue::default();
    for (path, meta) in entries {
        if let Err(error) = std::fs::remove_file(&path) {
            if error.kind() == std::io::ErrorKind::NotFound {
                continue;
            }
            if !recorded {
                return Err(io_error(error));
            }
            residue_at(&mut residue, &path, meta.len());
        }
    }
    if !recorded && dirty {
        sync_directory(store)?;
    }
    Ok(residue)
}

/// Scratch comes first to free disk space. The operation record stays until
/// the installed Store has released its intent and all artifacts are gone.
pub(crate) fn settle(
    store: &Path,
    request: &CompactRequest,
    catalog_id: &[u8],
) -> HistoryResult<CompactResidue> {
    let id = &request.op_id;
    let mut residue = clear_artifacts(store, catalog_id, Some(id), true)?;
    stop_at(request, CompactFailpoint::DuringSettle)?;
    // Hold the lane through unlink. An adopter must see the locked marker
    // or its absence, never a disappearing file between stat and open.
    let settled = Writer::acquire(store).is_ok_and(|writer| {
        let cleared = clear_installed_mark(store, id)
            && (!residue.artifacts.is_empty() || remove_op_record(store, id).is_ok());
        writer.release().is_ok() && cleared
    });
    if !settled {
        let path = op_path(store);
        residue_at(
            &mut residue,
            &path,
            metadata(&path)?.map_or(0, |meta| meta.len()),
        );
    }
    let _ = sync_directory(store);
    if !residue.artifacts.is_empty() {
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
    let Ok(mut connection) = Connection::open_with_flags(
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
    // The source may have been replaced since seal. A Store without this
    // intent owns its own working rows, even when it shares the same name.
    let cleared = (|| -> rusqlite::Result<()> {
        let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if tx.execute("DELETE FROM gc_intent WHERE op_id=?1", [op_id.as_slice()])? > 0 {
            tx.execute("DELETE FROM kept_node", [])?;
        }
        tx.commit()
    })();
    connection.close().is_ok() && cleared.is_ok()
}

/// Definite failures before the rename can discard only the scratch the
/// current run created. In particular a failed exclusive create grants no
/// right to remove the target or its sidecars.
pub(crate) fn abort_before_install(
    store: &Path,
    visited: &Path,
    id: &[u8; 16],
    built_catalog: Option<&[u8]>,
) {
    let clean = match built_catalog {
        Some(catalog) => {
            let Ok(residue) = clear_artifacts(store, catalog, Some(id), true) else {
                return;
            };
            residue.artifacts.is_empty()
        }
        None => discard(visited),
    };
    if clear_installed_mark(store, id) && clean {
        let _ = remove_op_record(store, id);
    }
    let _ = sync_directory(store);
}

fn discard(path: &Path) -> bool {
    let mut clean = true;
    for file in sidecars(path).iter().map(PathBuf::as_path).chain([path]) {
        match metadata(file) {
            Ok(None) => {}
            Ok(Some(meta)) if meta.is_file() => clean &= std::fs::remove_file(file).is_ok(),
            _ => clean = false,
        }
    }
    clean
}

pub(crate) fn abort_run(
    history: &crate::HistoryProvider,
    store: &Path,
    visited: &Path,
    id: &[u8; 16],
) {
    let clean = discard(visited);
    if history.gc_release(id).is_ok() && history.clear_kept_node().is_ok() && clean {
        let _ = remove_op_record(store, id);
    }
    let _ = sync_directory(store);
}

impl InstalledReport {
    /// Successful install and G + 1 replay answer the same measured totals.
    pub(crate) fn receipt(self, before: u64, rows: u64, residue: CompactResidue) -> CompactReceipt {
        receipt(ReceiptFacts {
            path: CompactPath::Rebuild,
            generation_before: before,
            generation_after: before.saturating_add(1),
            dead_bytes: self.dead_bytes,
            logical_discarded: self.logical_discarded,
            sqlite_reusable: Some(self.backend_reusable),
            physical_shrink: self.physical_shrink,
            kept_waste: self.kept_waste,
            peak_temp_bytes: self.peak_temp,
            residue,
            total_stored: self.total_stored,
            history_rows: rows,
        })
    }
}

/// Under the writer lane, reject a live worker before touching any artifact.
/// At G redecide on the original Store. Only G + 1 replays a saved report.
pub(crate) fn settle_leftover(
    history: &crate::HistoryProvider,
    store: &Path,
    generation: u64,
    metrics: &mut RunMetrics,
    owner_live: Option<OwnerLiveness>,
    catalog_id: &[u8],
) -> HistoryResult<Option<CompactReceipt>> {
    let Some(meta) = metadata(&op_path(store))? else {
        clear_artifacts(store, catalog_id, None, false)?;
        return Ok(None);
    };
    if !meta.is_file() {
        return Err(HistoryError::Integrity(
            "compaction record is not a regular file",
        ));
    }
    let op = RunOp::read(store).ok_or(HistoryError::Integrity("unreadable compaction record"))?;
    if op.catalog_id != catalog_id {
        return Err(HistoryError::Integrity("compaction record catalog"));
    }
    let status = &op.status;
    let before = u64::try_from(status.generation)
        .map_err(|_| HistoryError::Integrity("compaction record generation"))?;
    if before > generation {
        return Err(HistoryError::Integrity("compaction record generation"));
    }
    if op.busy(owner_live) {
        return Err(HistoryError::BusyOp(Box::new(OpConflict::new(
            GcIntentKind::Compaction,
            GcScopeKind::Store,
            "store",
            Some(status.phase.clone()),
            hex(&status.op_id),
            false,
        ))));
    }
    let residue = clear_artifacts(store, catalog_id, None, true)?;
    if !residue.artifacts.is_empty() {
        return Err(HistoryError::Integrity(
            "recorded compaction artifact could not be removed",
        ));
    }
    history.gc_release(&status.op_id)?;
    history.clear_kept_node()?;
    remove_op_record(store, &status.op_id)?;
    sync_directory(store)?;
    metrics.leftover_settled = true;
    Ok(op
        .installed
        .filter(|_| generation == before.saturating_add(1))
        .map(|report| report.receipt(before, op.history_rows, residue)))
}

fn acquisition_error(error: AcquisitionError) -> HistoryError {
    match error {
        AcquisitionError::Persistence(PersistenceError::Busy) => HistoryError::Busy,
        AcquisitionError::Persistence(PersistenceError::Uncertain) => HistoryError::UnknownOutcome,
        _ => HistoryError::Integrity("acquisition cleanup"),
    }
}

/// Refuse live work and legacy gc_op before discarding abandoned Init rows.
pub(crate) fn prepare_working_rows(
    session: &std::sync::Arc<Session>,
    acquisition: &AcquisitionProvider,
) -> HistoryResult<()> {
    if std::fs::symlink_metadata(&session.path).is_err() {
        return Ok(());
    }
    let (connection, writer) = session.admitted_read_only()?;
    if let Some(writer) = writer {
        writer.release().map_err(|_| HistoryError::UnknownOutcome)?;
    }
    let exists = |table: &str, predicate: &str| -> HistoryResult<bool> {
        Ok(table_present(&connection, table)?
            && connection
                .query_row(
                    &format!("SELECT EXISTS(SELECT 1 FROM {table}{predicate})"),
                    [],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(db_error)?)
    };
    if exists("gc_op", " WHERE id=1")? {
        return Err(HistoryError::Busy);
    }
    if exists("merge_operation", "")? || exists("merge_record", "")? {
        return Err(HistoryError::BusyWorkingRows(
            "compaction refused: live working rows remain in merge_operation/merge_record",
        ));
    }
    let has_init_op = table_present(&connection, "init_operation")?;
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
    let mut orphan_deletes = Vec::new();
    for table in ["init_host_file", "init_entry"] {
        let predicate = if has_init_op {
            format!(" WHERE NOT EXISTS (SELECT 1 FROM init_operation o WHERE o.operation_id = {table}.operation_id)")
        } else {
            String::new()
        };
        if exists(table, &predicate)? {
            orphan_deletes.push(format!("DELETE FROM {table}{predicate}"));
        }
    }
    let _ = connection.close();
    if init_ops.is_empty() && orphan_deletes.is_empty() {
        return Ok(());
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
    if !dead_intent_ops.is_empty() || !orphan_deletes.is_empty() {
        session
            .run::<_, crate::backend::error::BackendError>(true, |tx| {
                for sql in &orphan_deletes {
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
    Ok(())
}
