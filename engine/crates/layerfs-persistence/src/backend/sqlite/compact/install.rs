//! §10 install fence, directory sync, atomic rename and §9 residue settling.

use super::build::table_present;
use super::op::{
    artifact_paths, hex, op_path, op_temporary_path, remove_op_record, sidecars, stop_at,
    with_suffix, InstalledReport, RunOp,
};
use super::types::{db_error, io_error, MarkTuple};
use super::verify::{file_tuple, open_immutable};
use crate::backend::error::BackendError;
use crate::backend::sqlite::lane::writer_admission::Writer;
use crate::backend::sqlite::lifecycle::seal::SealedFacts;
use crate::backend::sqlite::session::connection::Session;
use crate::gc::compact::{
    receipt, CompactFailpoint, CompactPath, CompactReceipt, CompactRequest, CompactResidue,
    OwnerLiveness, ReceiptFacts,
};
use crate::gc::metrics::RunMetrics;
use layerfs_history::error::{HistoryError, HistoryResult, OpConflict};
use layerfs_history::records::{GcIntentKind, GcScopeKind};
use layerfs_history::HistoryCatalog;
use rusqlite::{Connection, OpenFlags};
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

/// Refuse what an older engine may still be at: its `gc_op` row, its merge
/// rows. Answers whether an import of a version before layerfs-project#544
/// left rows.
pub(crate) fn refuse_older_work(session: &std::sync::Arc<Session>) -> HistoryResult<bool> {
    if std::fs::symlink_metadata(&session.path).is_err() {
        return Ok(false);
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
    Ok(exists("init_operation", "")? || exists("init_entry", "")? || exists("init_host_file", "")?)
}

/// Deletes the rows an import of a version before layerfs-project#544 left. The
/// caller holds the lane, and no import that may live is registered: the rows
/// could be its own.
pub(crate) fn discard_older_rows(session: &Session) -> HistoryResult<()> {
    session
        .run::<_, BackendError>(true, |tx| {
            for table in ["init_host_file", "init_entry", "init_operation"] {
                tx.query(&format!("DELETE FROM {table}"), Vec::new())?;
            }
            Ok(())
        })
        .map_err(HistoryError::from)
}
