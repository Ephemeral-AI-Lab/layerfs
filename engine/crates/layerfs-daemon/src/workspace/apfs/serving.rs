//! Live state and control hooks for a mounted macOS APFSX sparse-raw Workspace.
use super::{
    commit::produce_direct_root,
    image::{ApfsCache, DetachOutcome},
    inspect::{
        build_dirty_report, diff_live, has_conflict_markers, ApfsDiffSummary, OverlayDirtyContext,
    },
    lazy_http::LazyHttpServer,
    manifest::{EntryKind, Manifest},
    materialize::reset_to_installed,
    plan::{join_os_path, plan_direct_commit, DirectPlan},
    scan::is_clean_against_manifest,
};
use crate::store::{BoundWorkspace, CommitFailure, CommitOptions, CommitSuccess};
use layerfs_content::{filesystem::FilesystemRootId, ObjectId};
use layerfs_protocol::daemon::{DirtyReport, MountWork, WorkspaceToken};
use std::{
    collections::HashSet,
    fmt, fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
};

struct ApfsState {
    manifest: Manifest,
    base_root: ObjectId,
    clean_commit_root: Option<ObjectId>,
}

/// One mounted macOS APFSX Workspace owned by `Exported`.
pub(crate) struct ApfsExport {
    dev_node: String,
    mount_point: PathBuf,
    image_path: PathBuf,
    cache: Arc<ApfsCache>,
    lazy_server: Option<LazyHttpServer>,
    state: Mutex<ApfsState>,
    syncs: AtomicU64,
}

impl ApfsExport {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        dev_node: String,
        mount_point: PathBuf,
        image_path: PathBuf,
        cache: Arc<ApfsCache>,
        lazy_server: Option<LazyHttpServer>,
        base_root: ObjectId,
        manifest: Manifest,
        promote_on_clean: Option<ObjectId>,
    ) -> Self {
        Self {
            dev_node,
            mount_point,
            image_path,
            cache,
            lazy_server,
            state: Mutex::new(ApfsState {
                manifest,
                base_root,
                clean_commit_root: promote_on_clean,
            }),
            syncs: AtomicU64::new(0),
        }
    }

    pub(crate) fn work(&self) -> MountWork {
        let syncs = self.syncs.load(Ordering::Relaxed);
        MountWork {
            loops_configured: 1,
            loops_entered: 1,
            loops_exited: 0,
            loops_joined: 0,
            active: 0,
            retained: 0,
            completed: syncs,
            served: syncs,
            inline: 0,
            refused: 0,
            terminal: 0,
            forget_units: 0,
        }
    }

    /// Scans `mount_point` against `Manifest` and prepares a direct-commit
    /// plan while holding no overlay write locks.
    pub(crate) fn prepare_commit(&self, workspace: &BoundWorkspace) -> Result<DirectPlan, String> {
        let state = self
            .state
            .lock()
            .map_err(|_| "apfs state lock poisoned".to_owned())?;
        let plan = plan_direct_commit(&self.mount_point, &state.manifest, workspace)?;
        self.syncs.fetch_add(1, Ordering::Relaxed);
        Ok(plan)
    }

    /// Runs a prepared direct-from-APFSX Commit without staging payloads into
    /// the Workspace overlay. Updates `Manifest` only after publication succeeds.
    pub(crate) fn execute_commit(
        &self,
        workspace: &BoundWorkspace,
        options: &CommitOptions,
        plan: DirectPlan,
    ) -> Result<CommitSuccess, Box<CommitFailure>> {
        let work_dir = self.mount_point.clone();
        match plan {
            DirectPlan::Unchanged => workspace.commit_direct(options, false, |ctx, _| {
                let local_root = ObjectId::from_bytes(&ctx.capture.base_root).map_err(|error| {
                    crate::store::CommitError::Content {
                        error,
                        provider: None,
                    }
                })?;
                Ok(FilesystemRootId(local_root))
            }),
            DirectPlan::Changed(change_plan) => {
                let mut next_manifest = change_plan.next_manifest.clone();
                let temp_dirs = change_plan.temp_dirs.clone();
                let toggled_files = change_plan.toggled_files.clone();
                let scratch_root = self
                    .image_path
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(std::env::temp_dir);
                let res = workspace.commit_direct(options, true, move |ctx, consumer| {
                    produce_direct_root(&work_dir, &scratch_root, &change_plan, ctx, consumer)
                })?;

                if res.replaced.is_none() {
                    if let Some(layerfs_history::CommitOutcome::Committed { ref record, .. }) =
                        res.history
                    {
                        refresh_toggled_entries(
                            &self.mount_point,
                            &temp_dirs,
                            &toggled_files,
                            &mut next_manifest,
                        );
                        if let Ok(mut state) = self.state.lock() {
                            state.manifest = next_manifest;
                            state.base_root = record.root;
                            state.clean_commit_root = if self.lazy_server.is_none() {
                                Some(record.root)
                            } else {
                                None
                            };
                        }
                    }
                }
                Ok(res)
            }
        }
    }

    /// Computes live APFSX uncommitted diffs without touching `overlay.sqlite`.
    pub(crate) fn diff_summary(&self) -> Result<ApfsDiffSummary, String> {
        let state = self
            .state
            .lock()
            .map_err(|_| "apfs state lock poisoned".to_owned())?;
        self.syncs.fetch_add(1, Ordering::Relaxed);
        diff_live(&self.mount_point, &state.manifest)
    }

    /// Builds a `DirtyReport` directly from APFSX state without overlay staging.
    pub(crate) fn dirty_report(
        &self,
        token: WorkspaceToken,
        overlay: OverlayDirtyContext<'_>,
    ) -> Result<Option<DirtyReport>, String> {
        let state = self
            .state
            .lock()
            .map_err(|_| "apfs state lock poisoned".to_owned())?;
        self.syncs.fetch_add(1, Ordering::Relaxed);
        build_dirty_report(token, &self.mount_point, &state.manifest, overlay)
    }

    pub(crate) fn has_markers(&self, rel_slash_path: &str) -> bool {
        has_conflict_markers(&self.mount_point, rel_slash_path)
    }

    /// Reconciles the live APFSX tree when a merged Commit installed a root
    /// different from what the Workspace previously showed.
    pub(crate) fn apply_installed(
        &self,
        workspace: &BoundWorkspace,
        installed: ObjectId,
    ) -> Result<(), String> {
        let op = workspace
            .operation()
            .map_err(|e| format!("apfs install operation: {e}"))?;
        let base = op
            .workspace()
            .base()
            .map_err(|e| format!("apfs install base: {e}"))?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| "apfs state lock poisoned".to_owned())?;
        let manifest = reset_to_installed(&base, op.ports(), &self.mount_point)?;
        state.manifest = manifest;
        state.base_root = installed;
        state.clean_commit_root = if self.lazy_server.is_none() {
            Some(installed)
        } else {
            None
        };
        Ok(())
    }

    /// Checks right before a detach whether this image represents an uncached
    /// clean committed/cold root that should be promoted into `apfs-cache`.
    pub(crate) fn prepare_promote_before_detach(&self) -> Option<(ObjectId, Manifest)> {
        if self.lazy_server.is_some() {
            return None;
        }
        let state = self.state.lock().ok()?;
        let root = state.clean_commit_root?;
        if self.cache.has_cached_root(root) {
            return None;
        }
        if is_clean_against_manifest(&self.mount_point, &state.manifest).unwrap_or(false) {
            Some((root, state.manifest.clone()))
        } else {
            None
        }
    }

    pub(crate) fn detach(&self, force: bool) -> DetachOutcome {
        let out = self
            .cache
            .detach_image(&self.mount_point, &self.dev_node, force);
        if matches!(out, DetachOutcome::Detached) {
            if let Some(ref srv) = self.lazy_server {
                srv.stop();
            }
        }
        out
    }

    /// Disposes or promotes the detached sparse raw image and removes the mount
    /// dir unless it was an explicit adopted `--path` target.
    pub(crate) fn finish_after_detach(&self, promote: Option<(ObjectId, Manifest)>, adopted: bool) {
        if !adopted {
            let _ = fs::remove_dir(&self.mount_point);
        }
        match promote {
            Some((root, manifest)) => {
                self.cache
                    .promote_clean_image(&self.image_path, &manifest, root);
            }
            None => {
                self.cache.unlink_async(self.image_path.clone());
            }
        }
    }
}

/// Refreshes `ctime` only on entries whose permissions commit actually toggled,
/// and only while live `(ino, mode, size, mtime)` still match the committed plan
/// so concurrent writes to unreadable files are never swallowed.
pub fn refresh_toggled_entries(
    work_dir: &Path,
    temp_dirs: &[Vec<u8>],
    toggled_files: &[Vec<u8>],
    manifest: &mut Manifest,
) {
    for rel in temp_dirs {
        if let Some(entry) = manifest.entries.get_mut(rel) {
            if entry.kind == EntryKind::Dir && entry.mode & 0o100 == 0 {
                let full = join_os_path(work_dir, rel);
                if let Ok(meta) = fs::symlink_metadata(&full) {
                    if meta.is_dir()
                        && meta.ino() == entry.apfs_ino
                        && (meta.mode() & 0o1777) == entry.mode
                    {
                        entry.ctime_sec = meta.ctime();
                        entry.ctime_nsec = u32::try_from(meta.ctime_nsec()).unwrap_or(0);
                    }
                }
            }
        }
    }

    let mut refreshed_inos: HashSet<u64> = HashSet::new();
    for rel in toggled_files {
        let Some(entry) = manifest.entries.get_mut(rel) else {
            continue;
        };
        if entry.kind != EntryKind::File || entry.mode & 0o400 != 0 {
            continue;
        }
        let full = join_os_path(work_dir, rel);
        let Ok(meta) = fs::symlink_metadata(&full) else {
            continue;
        };
        if meta.is_file()
            && meta.ino() == entry.apfs_ino
            && (meta.mode() & 0o777) == entry.mode
            && meta.size() == entry.size
            && meta.mtime() == entry.mtime_sec
            && u32::try_from(meta.mtime_nsec()).unwrap_or(0) == entry.mtime_nsec
        {
            entry.ctime_sec = meta.ctime();
            entry.ctime_nsec = u32::try_from(meta.ctime_nsec()).unwrap_or(0);
            refreshed_inos.insert(entry.apfs_ino);
        }
    }
    if !refreshed_inos.is_empty() {
        for (rel, entry) in manifest.entries.iter_mut() {
            if entry.kind == EntryKind::File && refreshed_inos.contains(&entry.apfs_ino) {
                let full = join_os_path(work_dir, rel);
                if let Ok(meta) = fs::symlink_metadata(&full) {
                    if meta.is_file()
                        && meta.ino() == entry.apfs_ino
                        && (meta.mode() & 0o777) == entry.mode
                        && meta.size() == entry.size
                        && meta.mtime() == entry.mtime_sec
                        && u32::try_from(meta.mtime_nsec()).unwrap_or(0) == entry.mtime_nsec
                    {
                        entry.ctime_sec = meta.ctime();
                        entry.ctime_nsec = u32::try_from(meta.ctime_nsec()).unwrap_or(0);
                    }
                }
            }
        }
    }
}

impl fmt::Debug for ApfsExport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApfsExport")
            .field("dev_node", &self.dev_node)
            .field("mount_point", &self.mount_point)
            .field("image_path", &self.image_path)
            .finish()
    }
}
