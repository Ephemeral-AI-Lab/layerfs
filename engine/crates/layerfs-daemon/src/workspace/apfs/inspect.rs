//! Direct APFSX live inspection (`dirty`, `status` counts, and `list_changes`)
//! computed straight from `getattrlistbulk(2)` against `Manifest`.
use super::{
    manifest::{EntryKind, Manifest, ManifestEntry},
    oracle::LazyScanOracle,
    plan::join_os_path,
    scan::{matches_manifest, scan_diff_with_oracle, scan_live_with_oracle, ScanDiffOutcome},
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
pub struct ApfsChange {
    pub path: String,
    pub kind: &'static str,
    pub is_dir: bool,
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
pub struct ApfsDiffSummary {
    pub dirty_inodes: u64,
    pub dirty_entries: u64,
    pub dirty_payload_bytes: u64,
    pub paths: Vec<ApfsChange>,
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

#[derive(Default)]
struct DiffAcc {
    dirty_inodes: u64,
    dirty_entries: u64,
    dirty_payload_bytes: u64,
    changes: BTreeMap<String, (&'static str, bool)>,
}

impl DiffAcc {
    fn root_modified(&mut self) {
        self.dirty_inodes += 1;
        self.changes.insert("/".to_owned(), ("Modified", true));
    }

    fn record_upsert(&mut self, rel: &[u8], cur: &ManifestEntry, old: Option<&ManifestEntry>) {
        let path = format!("/{}", String::from_utf8_lossy(rel));
        self.dirty_inodes += 1;
        if cur.kind == EntryKind::File {
            self.dirty_payload_bytes = self.dirty_payload_bytes.saturating_add(cur.size);
        }
        let kind = match old {
            None => {
                self.dirty_entries += 1;
                "Added"
            }
            Some(prev) => {
                if cur.kind != prev.kind || cur.apfs_ino != prev.apfs_ino {
                    self.dirty_entries += 1;
                }
                "Modified"
            }
        };
        self.changes
            .insert(path, (kind, cur.kind == EntryKind::Dir));
    }

    fn record_removed(&mut self, rel: &[u8], old: &ManifestEntry) {
        self.dirty_entries += 1;
        let path = format!("/{}", String::from_utf8_lossy(rel));
        self.changes
            .insert(path, ("Removed", old.kind == EntryKind::Dir));
    }

    fn finish(self) -> ApfsDiffSummary {
        let mut paths: Vec<ApfsChange> = self
            .changes
            .into_iter()
            .map(|(path, (kind, is_dir))| ApfsChange { path, kind, is_dir })
            .collect();
        paths.sort_by(|a, b| a.path.split('/').cmp(b.path.split('/')));
        ApfsDiffSummary {
            dirty_inodes: self.dirty_inodes,
            dirty_entries: self.dirty_entries,
            dirty_payload_bytes: self.dirty_payload_bytes,
            paths,
        }
    }
}

/// Computes all path-level changes between `manifest` and the live APFSX tree.
pub fn diff_live(work_dir: &Path, manifest: &Manifest) -> Result<ApfsDiffSummary, String> {
    diff_live_with_oracle(work_dir, manifest, None)
}

/// [`diff_live`], using `oracle` on lazy HTTP mounts to skip untouched subtrees.
pub(crate) fn diff_live_with_oracle(
    work_dir: &Path,
    manifest: &Manifest,
    oracle: Option<&LazyScanOracle>,
) -> Result<ApfsDiffSummary, String> {
    match scan_diff_with_oracle(work_dir, manifest, oracle)? {
        ScanDiffOutcome::Clean => return Ok(ApfsDiffSummary::empty()),
        ScanDiffOutcome::Delta {
            root_mode,
            upserted,
            ..
        } => {
            let mut acc = DiffAcc::default();
            if root_mode != manifest.root_mode {
                acc.root_modified();
            }
            for (rel, cur) in &upserted {
                acc.record_upsert(rel, cur, manifest.entries.get(rel));
            }
            return Ok(acc.finish());
        }
        ScanDiffOutcome::HasRemovals => {}
    }

    let live = scan_live_with_oracle(work_dir, Some(manifest), oracle)?;
    if matches_manifest(&live, manifest) {
        return Ok(ApfsDiffSummary::empty());
    }
    let mut acc = DiffAcc::default();
    if live.root_mode != manifest.root_mode {
        acc.root_modified();
    }
    for (rel, old) in &manifest.entries {
        match live.entries.get(rel) {
            None => acc.record_removed(rel, old),
            Some(cur) if !old.matches_live(cur) => acc.record_upsert(rel, cur, Some(old)),
            Some(_) => {}
        }
    }
    for (rel, cur) in &live.entries {
        if !manifest.entries.contains_key(rel) {
            acc.record_upsert(rel, cur, None);
        }
    }
    Ok(acc.finish())
}

/// Overlay-side dirty counts & flags combined with the APFSX diff.
pub(crate) struct OverlayDirtyContext<'a> {
    pub(crate) dirty_inodes: u64,
    pub(crate) dirty_entries: u64,
    pub(crate) has_capture_or_consolidating: bool,
    pub(crate) moved: bool,
    pub(crate) pending: Option<&'a [String]>,
}

/// Builds a `DirtyReport` directly from the live APFSX diff combined with pending
/// merge/overlay state, or `None` when completely clean.
pub(crate) fn build_dirty_report(
    token: WorkspaceToken,
    work_dir: &Path,
    manifest: &Manifest,
    oracle: Option<&LazyScanOracle>,
    overlay: OverlayDirtyContext<'_>,
) -> Result<Option<DirtyReport>, String> {
    let diff = diff_live_with_oracle(work_dir, manifest, oracle)?;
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
        inodes: overlay.dirty_inodes.saturating_add(diff.dirty_inodes),
        entries: overlay.dirty_entries.saturating_add(diff.dirty_entries),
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
    let Ok(file) = meta.is_file().then(|| File::open(&full)).transpose() else {
        return false;
    };
    let Some(file) = file else {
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
