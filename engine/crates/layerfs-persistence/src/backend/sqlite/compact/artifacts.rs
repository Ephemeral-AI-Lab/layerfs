//! Rebuild scratch names and removal of a matching operation record.

use super::op::{hex, op_path, with_suffix, RunOp};
use super::types::io_error;
use layerfs_history::error::{HistoryError, HistoryResult};
use std::path::{Path, PathBuf};

/// The legacy fresh rebuild suffix, kept for legacy settlement and the
/// unrecorded-stray refusal only; new runs build a per-run `.lfs-rebuild-*.db`.
const COMPACT_SUFFIX: &str = ".compact";

/// The legacy visited scratch suffix, for legacy settlement and stray refusal.
const VISITED_SUFFIX: &str = ".compact-visited";

/// The legacy fixed SQLite artifact suffixes, without the variable `-mj*`
/// journals: the legacy staged file and visited names plus `.compact-op.tmp`.
/// The temporary marker is still written. The other fixed names are only
/// used to settle legacy records or refuse unrecorded strays.
const ARTIFACT_SUFFIXES: [&str; 7] = [
    COMPACT_SUFFIX,
    ".compact-journal",
    ".compact-wal",
    ".compact-shm",
    VISITED_SUFFIX,
    ".compact-visited-journal",
    ".compact-op.tmp",
];

pub(crate) fn clear_temporary(tmp: &Path) -> HistoryResult<()> {
    match std::fs::symlink_metadata(tmp) {
        Ok(meta) if meta.is_file() => std::fs::remove_file(tmp).map_err(io_error),
        Ok(_) => Err(HistoryError::Integrity(
            "compaction temporary record is not a regular file",
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io_error(e)),
    }
}

/// True when `<store>.compact-op` still names `op_id`.
fn op_record_names(store: &Path, op_id: &[u8; 16]) -> bool {
    RunOp::read(store).is_some_and(|recorded| recorded.status.op_id == *op_id)
}

/// Removes `<store>.compact-op` only while it still names `op_id`: a record
/// another run wrote is never deleted. A record that names `op_id` and cannot
/// be removed is the `Integrity` refusal a settle or abort reports.
pub(crate) fn remove_op_record(store: &Path, op_id: &[u8; 16]) -> HistoryResult<()> {
    if !op_record_names(store, op_id) {
        return Ok(());
    }
    let path = op_path(store);
    if std::fs::remove_file(&path).is_err() && std::fs::symlink_metadata(&path).is_ok() {
        return Err(HistoryError::Integrity("compaction record"));
    }
    Ok(())
}

/// The incomplete op record an op write leaves when it dies before its rename.
pub(crate) fn op_temporary_path(store: &Path) -> PathBuf {
    with_suffix(&op_path(store), ".tmp")
}

/// The namespace belongs to one Store filename in this directory and one
/// catalog. Hash the raw name to keep path components short even on long or
/// non-UTF-8 Store names. Fixed-size catalog ids separate the two inputs.
fn scratch_prefix(store: &Path, catalog_id: &[u8]) -> String {
    let name = store.file_name().unwrap_or_default();
    let scope = blake3::Hasher::new()
        .update(catalog_id)
        .update(name.as_encoded_bytes())
        .finalize();
    format!(".lfs-rebuild-{}-", hex(&scope.as_bytes()[..16]))
}

fn scratch_name(rest: &str, only_op: Option<&str>) -> bool {
    let Some((op, rest)) = rest.split_once('-') else {
        return false;
    };
    let Some((nonce, tail)) = rest.split_once('.') else {
        return false;
    };
    let id = |s: &str| s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    let side = tail
        .strip_prefix("db")
        .or_else(|| tail.strip_prefix("visited"));
    id(op)
        && id(nonce)
        && only_op.is_none_or(|want| want == op)
        && side
            .is_some_and(|s| matches!(s, "" | "-wal" | "-shm" | "-journal") || s.starts_with("-mj"))
}

/// One directory walk for legacy super-journals and this Store's scratch.
/// Fail before callers unlink anything if the inventory is incomplete.
pub(crate) fn artifact_paths(
    store: &Path,
    catalog_id: &[u8],
    only_op: Option<&[u8; 16]>,
) -> HistoryResult<(Vec<PathBuf>, Vec<PathBuf>)> {
    let mut legacy: Vec<_> = ARTIFACT_SUFFIXES
        .iter()
        .map(|suffix| with_suffix(store, suffix))
        .collect();
    let mj = with_suffix(store, ".compact-mj");
    let mj = mj.file_name().unwrap_or_default().as_encoded_bytes();
    let prefix = scratch_prefix(store, catalog_id);
    let op = only_op.map(|id| hex(id));
    let mut scratch = Vec::new();
    let parent = store
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    for entry in std::fs::read_dir(parent).map_err(io_error)? {
        let entry = entry.map_err(io_error)?;
        let name = entry.file_name();
        if name.as_encoded_bytes().starts_with(mj) {
            legacy.push(entry.path());
        } else if name
            .to_str()
            .and_then(|s| s.strip_prefix(&prefix))
            .is_some_and(|rest| scratch_name(rest, op.as_deref()))
        {
            scratch.push(entry.path());
        }
    }
    scratch.sort_unstable();
    Ok((legacy, scratch))
}

/// Keep both scratch files in the Store directory for the atomic rename.
pub(crate) fn scratch_paths(
    store: &Path,
    catalog_id: &[u8],
    op_id: &[u8; 16],
    nonce: &[u8; 16],
) -> (PathBuf, PathBuf) {
    let prefix = scratch_prefix(store, catalog_id);
    let stem = format!("{prefix}{}-{}", hex(op_id), hex(nonce));
    let path = store.with_file_name(stem);
    (path.with_extension("db"), path.with_extension("visited"))
}
