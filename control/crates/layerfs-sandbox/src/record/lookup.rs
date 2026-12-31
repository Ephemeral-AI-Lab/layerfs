//! Fast Workspace record lookup and single-pass mount admission inventory.
//!
//! `workspace/<id>.json` records written by LayerFS are compact, unescaped
//! single-line JSON. ID lookups read the single target file directly (`O(1)`).
//! Name/path lookups and mount inventory stream `workspace/` once and skip
//! full JSON parsing when compact unescaped bytes cannot contain the target
//! field, falling back to full parsing for pretty-printed or escaped JSON.
use crate::record::WorkspaceRecord;
use layerfs_home::reply::outcome::failed;
use layerfs_protocol::sdk::SdkRefusal;
use std::fs;
use std::path::{Path, PathBuf};

type Result<T> = std::result::Result<T, SdkRefusal>;

thread_local! {
    static WORKSPACE_RECORD_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static WORKSPACE_RECORD_PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn note_record_read() {
    WORKSPACE_RECORD_READS.with(|c| c.set(c.get() + 1));
}

fn note_record_parse() {
    WORKSPACE_RECORD_PARSES.with(|c| c.set(c.get() + 1));
}

/// Resets internal Workspace record discovery counters for this thread (reads, JSON parses).
#[doc(hidden)]
pub fn reset_discovery_counts() {
    WORKSPACE_RECORD_READS.with(|c| c.set(0));
    WORKSPACE_RECORD_PARSES.with(|c| c.set(0));
}

/// Returns `(file_reads, json_parses)` performed by Workspace record discovery on this thread.
#[doc(hidden)]
pub fn discovery_counts() -> (usize, usize) {
    (
        WORKSPACE_RECORD_READS.with(std::cell::Cell::get),
        WORKSPACE_RECORD_PARSES.with(std::cell::Cell::get),
    )
}

/// True when `raw` contains no JSON escapes (`\`) and no whitespace adjacent
/// to `:`, so any plain ASCII string field `"key":"value"` must appear verbatim.
fn is_compact_unescaped(raw: &[u8]) -> bool {
    let mut prev = 0u8;
    for &b in raw {
        if b == b'\\' {
            return false;
        }
        if b == b':' && matches!(prev, b' ' | b'\t' | b'\n' | b'\r') {
            return false;
        }
        if prev == b':' && matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
            return false;
        }
        prev = b;
    }
    true
}

fn plain_json_value(value: &str) -> bool {
    value.bytes().all(|b| b >= 0x20 && b != b'"' && b != b'\\')
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.len() > haystack.len() {
        return false;
    }
    let first = needle[0];
    let last_start = haystack.len() - needle.len();
    let mut i = 0;
    while i <= last_start {
        if let Some(off) = haystack[i..=last_start].iter().position(|&b| b == first) {
            let pos = i + off;
            if &haystack[pos..pos + needle.len()] == needle {
                return true;
            }
            i = pos + 1;
        } else {
            break;
        }
    }
    false
}

fn parse_record_bytes(path: &Path, raw: &[u8]) -> Option<WorkspaceRecord> {
    let text = std::str::from_utf8(raw).ok()?;
    note_record_parse();
    WorkspaceRecord::parse(path, text).ok()
}

/// Direct O(1) lookup of Workspace record `workspace/<id>.json` by 64-hex id.
pub fn workspace_by_id(directory: &Path, id: &str) -> Result<Option<(PathBuf, WorkspaceRecord)>> {
    if !layerfs_home::names::is_workspace_id(id) {
        return Ok(None);
    }
    let file = directory.join("workspace").join(format!("{id}.json"));
    let raw = match fs::read(&file) {
        Ok(raw) => {
            note_record_read();
            raw
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Ok(None),
    };
    let Some(record) = parse_record_bytes(&file, &raw) else {
        return Ok(None);
    };
    Ok((record.id() == Some(id)).then_some((file, record)))
}

/// Streams `workspace/*.json`, skipping JSON parsing for compact unescaped
/// records that cannot match `"field":"value"`, and stops on the first match.
pub fn find_workspace_by_field(
    directory: &Path,
    field: &str,
    value: &str,
    matches: impl Fn(&WorkspaceRecord) -> bool,
) -> Result<Option<(PathBuf, WorkspaceRecord)>> {
    let entries = match fs::read_dir(directory.join("workspace")) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        other => other.map_err(failed)?,
    };
    let needle = plain_json_value(value).then(|| format!("\"{field}\":\"{value}\""));
    for item in entries {
        let entry = item.map_err(failed)?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if name.starts_with('.') || !name.ends_with(".json") {
            continue;
        }
        let path = entry.path();
        let raw = match fs::read(&path) {
            Ok(raw) => {
                note_record_read();
                raw
            }
            Err(_) => continue,
        };
        if let Some(needle) = needle.as_deref() {
            if is_compact_unescaped(&raw) && !contains_bytes(&raw, needle.as_bytes()) {
                continue;
            }
        }
        let Some(record) = parse_record_bytes(&path, &raw) else {
            continue;
        };
        if matches(&record) {
            return Ok(Some((path, record)));
        }
    }
    Ok(None)
}

/// Finds the Workspace record in `directory` with name `name`, parsing only
/// the matching record (or non-compact fallback records).
pub fn find_workspace_by_name(
    directory: &Path,
    name: &str,
) -> Result<Option<(PathBuf, WorkspaceRecord)>> {
    find_workspace_by_field(directory, "name", name, |r| r.name() == Some(name))
}

/// Single-pass mount admission inventory of `workspace/`: checks name
/// collision, gathers candidate records for `store`, and notes whether any
/// `.release`/`.unmount` sidecars exist so `mount` avoids redundant scans.
pub struct MountInventory {
    /// `Some(store)` when `name` already belongs to a recorded Workspace
    /// (`store` is `None` if that record has no `store` field).
    pub name_collision: Option<Option<String>>,
    /// Candidate `.json` files whose raw bytes may belong to `store`.
    pub store_candidates: Vec<PathBuf>,
    /// True when at least one `.release` or `.unmount` file was seen.
    pub has_retired: bool,
}

/// Scans `workspace/` once for mount admission: zero JSON parses on the
/// happy path (free name, compact records, below capacity).
pub fn mount_inventory(
    directory: &Path,
    name: Option<&str>,
    store: &str,
) -> Result<MountInventory> {
    let mut inv = MountInventory {
        name_collision: None,
        store_candidates: Vec::new(),
        has_retired: false,
    };
    let entries = match fs::read_dir(directory.join("workspace")) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(inv),
        other => other.map_err(failed)?,
    };
    let name_needle = name
        .filter(|v| plain_json_value(v))
        .map(|v| format!("\"name\":\"{v}\""));
    let store_needle = plain_json_value(store).then(|| format!("\"store\":\"{store}\""));
    for item in entries {
        let entry = item.map_err(failed)?;
        let file_name = entry.file_name();
        let Some(fname) = file_name.to_str() else {
            continue;
        };
        if fname.ends_with(".release") || fname.ends_with(".unmount") {
            inv.has_retired = true;
            continue;
        }
        if fname.starts_with('.') || !fname.ends_with(".json") {
            continue;
        }
        let path = entry.path();
        let raw = match fs::read(&path) {
            Ok(raw) => {
                note_record_read();
                raw
            }
            Err(_) => continue,
        };
        let compact = is_compact_unescaped(&raw);
        let mut parsed: Option<Option<WorkspaceRecord>> = None;
        if let Some(wanted) = name {
            if inv.name_collision.is_none() {
                let maybe_name = match name_needle.as_deref() {
                    Some(needle) if compact => contains_bytes(&raw, needle.as_bytes()),
                    _ => true,
                };
                if maybe_name {
                    let rec = parse_record_bytes(&path, &raw);
                    if let Some(record) = rec.as_ref() {
                        if record.name() == Some(wanted) {
                            inv.name_collision = Some(record.store().map(str::to_owned));
                        }
                    }
                    parsed = Some(rec);
                }
            }
        }
        match parsed {
            Some(Some(record)) => {
                if record.store() == Some(store) {
                    inv.store_candidates.push(path);
                }
            }
            Some(None) => {}
            None => {
                let maybe_store = match store_needle.as_deref() {
                    Some(needle) if compact => contains_bytes(&raw, needle.as_bytes()),
                    _ => true,
                };
                if maybe_store {
                    inv.store_candidates.push(path);
                }
            }
        }
    }
    Ok(inv)
}

/// Exact count of Workspaces belonging to `store` when candidates reach
/// `limit`; skips parsing when `candidates.len() < limit` because the true
/// count cannot reach `limit`.
pub fn count_store_candidates(candidates: &[PathBuf], store: &str, limit: usize) -> usize {
    if candidates.len() < limit {
        return candidates.len();
    }
    let mut exact = 0;
    for path in candidates {
        let Ok(raw) = fs::read(path) else {
            continue;
        };
        note_record_read();
        if let Some(record) = parse_record_bytes(path, &raw) {
            if record.store() == Some(store) {
                exact += 1;
            }
        }
    }
    exact
}

/// The Workspace record in Sandbox folder `directory` whose path or name
/// is `path` (a name when it is not absolute), if any.
pub fn workspace_at(directory: &Path, path: &str) -> Result<Option<WorkspaceRecord>> {
    let found = if path.starts_with('/') {
        find_workspace_by_field(directory, "path", path, |r| r.path() == Some(path))?
    } else {
        find_workspace_by_name(directory, path)?
    };
    Ok(found.map(|(_, record)| record))
}
