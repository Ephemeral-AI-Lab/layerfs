//! Direct APFSX live inspection (`dirty`, `status` counts, and `list_changes`)
//! computed straight from `getattrlistbulk(2)` against `Manifest`, without
//! staging file payloads into `overlay.sqlite`.
use super::{
    manifest::{EntryKind, Manifest},
    plan::join_os_path,
    scan::{matches_manifest, scan_incremental, scan_live, IncrementalDelta},
};
use layerfs_protocol::daemon::{DirtyReport, WorkspaceToken};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{BufRead, BufReader},
    path::Path,
};

const DIRTY_PATHS_LIMIT: usize = 256;

/// One path-level change observed directly on an APFSX Workspace.
pub(crate) struct ApfsChange {
    pub(crate) path: String,
    pub(crate) kind: &'static str,
    pub(crate) is_dir: bool,
}

impl ApfsChange {
    pub(crate) fn lower_kind(&self) -> &'static str {
        match self.kind {
            "Added" => "added",
            "Removed" => "removed",
            _ => "modified",
        }
    }
}

/// Summary of uncommitted changes observed directly on an APFSX Workspace.
pub(crate) struct ApfsDiffSummary {
    pub(crate) dirty_inodes: u64,
    pub(crate) dirty_entries: u64,
    pub(crate) dirty_payload_bytes: u64,
    pub(crate) paths: Vec<ApfsChange>,
}

/// Computes all path-level changes between `manifest` and the live APFSX tree,
/// using `searchfs(2)` incremental scan when `search_since` is available.
pub(crate) fn diff_live(
    work_dir: &Path,
    manifest: &Manifest,
    search_since: Option<(i64, u32)>,
) -> Result<ApfsDiffSummary, String> {
    let ignore_fseventsd = !manifest.entries.contains_key(b".fseventsd".as_slice());
    if let Some(since) = search_since {
        if let Some(delta) = scan_incremental(work_dir, manifest, since, ignore_fseventsd)? {
            return Ok(diff_from_delta(manifest, delta));
        }
    }
    let live = scan_live(work_dir, ignore_fseventsd)?;
    if matches_manifest(&live, manifest) {
        return Ok(ApfsDiffSummary::empty());
    }

    let mut dirty_inodes = 0u64;
    let mut dirty_entries = 0u64;
    let mut dirty_payload_bytes = 0u64;
    let mut changes: BTreeMap<String, (&'static str, bool)> = BTreeMap::new();

    if live.root_mode != manifest.root_mode {
        dirty_inodes += 1;
        changes.insert("/".to_owned(), ("Modified", true));
    }

    for (rel, old) in &manifest.entries {
        let path = format!("/{}", String::from_utf8_lossy(rel));
        match live.entries.get(rel) {
            None => {
                dirty_entries += 1;
                changes.insert(path, ("Removed", old.kind == EntryKind::Dir));
            }
            Some(cur) => {
                if !old.matches_live(cur) {
                    dirty_inodes += 1;
                    if cur.kind != old.kind || cur.apfs_ino != old.apfs_ino {
                        dirty_entries += 1;
                    }
                    if cur.kind == EntryKind::File {
                        dirty_payload_bytes = dirty_payload_bytes.saturating_add(cur.size);
                    }
                    changes.insert(path, ("Modified", cur.kind == EntryKind::Dir));
                }
            }
        }
    }

    for (rel, cur) in &live.entries {
        if !manifest.entries.contains_key(rel) {
            dirty_inodes += 1;
            dirty_entries += 1;
            if cur.kind == EntryKind::File {
                dirty_payload_bytes = dirty_payload_bytes.saturating_add(cur.size);
            }
            let path = format!("/{}", String::from_utf8_lossy(rel));
            changes.insert(path, ("Added", cur.kind == EntryKind::Dir));
        }
    }

    let mut paths: Vec<ApfsChange> = changes
        .into_iter()
        .map(|(path, (kind, is_dir))| ApfsChange { path, kind, is_dir })
        .collect();
    paths.sort_by(|a, b| a.path.split('/').cmp(b.path.split('/')));
    Ok(ApfsDiffSummary {
        dirty_inodes,
        dirty_entries,
        dirty_payload_bytes,
        paths,
    })
}

impl ApfsDiffSummary {
    pub(crate) fn empty() -> Self {
        Self {
            dirty_inodes: 0,
            dirty_entries: 0,
            dirty_payload_bytes: 0,
            paths: Vec::new(),
        }
    }
}

fn diff_from_delta(manifest: &Manifest, delta: IncrementalDelta) -> ApfsDiffSummary {
    if delta.root_mode == manifest.root_mode && delta.changed.is_empty() {
        return ApfsDiffSummary::empty();
    }
    let mut dirty_inodes = 0u64;
    let mut dirty_entries = 0u64;
    let mut dirty_payload_bytes = 0u64;
    let mut changes: BTreeMap<String, (&'static str, bool)> = BTreeMap::new();
    if delta.root_mode != manifest.root_mode {
        dirty_inodes += 1;
        changes.insert("/".to_owned(), ("Modified", true));
    }
    for (rel, live_opt) in delta.changed {
        let path = format!("/{}", String::from_utf8_lossy(&rel));
        match (manifest.entries.get(&rel), live_opt) {
            (Some(old), None) => {
                dirty_entries += 1;
                changes.insert(path, ("Removed", old.kind == EntryKind::Dir));
            }
            (None, Some(cur)) => {
                dirty_inodes += 1;
                dirty_entries += 1;
                if cur.kind == EntryKind::File {
                    dirty_payload_bytes = dirty_payload_bytes.saturating_add(cur.size);
                }
                changes.insert(path, ("Added", cur.kind == EntryKind::Dir));
            }
            (Some(old), Some(cur)) => {
                dirty_inodes += 1;
                if cur.kind != old.kind || cur.apfs_ino != old.apfs_ino {
                    dirty_entries += 1;
                }
                if cur.kind == EntryKind::File {
                    dirty_payload_bytes = dirty_payload_bytes.saturating_add(cur.size);
                }
                changes.insert(path, ("Modified", cur.kind == EntryKind::Dir));
            }
            (None, None) => {}
        }
    }
    let mut paths: Vec<ApfsChange> = changes
        .into_iter()
        .map(|(path, (kind, is_dir))| ApfsChange { path, kind, is_dir })
        .collect();
    paths.sort_by(|a, b| a.path.split('/').cmp(b.path.split('/')));
    ApfsDiffSummary {
        dirty_inodes,
        dirty_entries,
        dirty_payload_bytes,
        paths,
    }
}

/// Overlay-side dirty counts & flags combined with the APFSX diff.
pub(crate) struct OverlayDirtyContext<'a> {
    pub(crate) dirty_inodes: u64,
    pub(crate) dirty_entries: u64,
    pub(crate) has_capture_or_consolidating: bool,
    pub(crate) moved: bool,
    pub(crate) pending: Option<&'a [String]>,
}

/// Builds a `DirtyReport` directly from the APFSX diff combined with pending
/// merge/overlay state, or `None` when completely clean.
pub(crate) fn build_dirty_report(
    token: WorkspaceToken,
    work_dir: &Path,
    manifest: &Manifest,
    search_since: Option<(i64, u32)>,
    vol_clean: bool,
    overlay: OverlayDirtyContext<'_>,
) -> Result<Option<DirtyReport>, String> {
    let diff = if vol_clean {
        ApfsDiffSummary::empty()
    } else {
        diff_live(work_dir, manifest, search_since)?
    };
    let total_inodes = overlay.dirty_inodes.saturating_add(diff.dirty_inodes);
    let total_entries = overlay.dirty_entries.saturating_add(diff.dirty_entries);
    if diff.paths.is_empty()
        && !overlay.has_capture_or_consolidating
        && !overlay.moved
        && overlay.pending.is_none()
    {
        return Ok(None);
    }

    let mut path_set: BTreeSet<String> = diff.paths.into_iter().map(|c| c.path).collect();
    if let Some(pending_paths) = overlay.pending {
        path_set.extend(pending_paths.iter().cloned());
    }
    let truncated = path_set.len() > DIRTY_PATHS_LIMIT || overlay.has_capture_or_consolidating;
    Ok(Some(DirtyReport {
        token,
        paths: path_set.into_iter().take(DIRTY_PATHS_LIMIT).collect(),
        inodes: total_inodes,
        entries: total_entries,
        pending_merge: overlay.pending.is_some() || overlay.moved,
        truncated,
    }))
}

/// Scans a regular file on APFSX for standard 3-way conflict markers.
pub(crate) fn has_conflict_markers(work_dir: &Path, rel_slash_path: &str) -> bool {
    let rel = rel_slash_path.trim_start_matches('/').as_bytes();
    if rel.is_empty() {
        return false;
    }
    let full = join_os_path(work_dir, rel);
    let Ok(meta) = std::fs::symlink_metadata(&full) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let Ok(file) = File::open(&full) else {
        return false;
    };
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    let mut state = 0u8;
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return false,
            Ok(_) => {
                if state == 0 && line.starts_with("<<<<<<< ") {
                    state = 1;
                } else if state == 1 && line.trim_end() == "=======" {
                    state = 2;
                } else if state == 2 && line.starts_with(">>>>>>> ") {
                    return true;
                }
            }
        }
    }
}
