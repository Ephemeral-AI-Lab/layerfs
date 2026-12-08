//! Live state and control hooks for a mounted macOS APFSX sparse-raw Workspace.
use super::{
    commit::produce_direct_root,
    image::{strip_macos_fseventsd, ApfsCache, DetachOutcome},
    inspect::{
        build_dirty_report, diff_live, has_conflict_markers, ApfsDiffSummary, OverlayDirtyContext,
    },
    lazy_http::LazyHttpServer,
    manifest::{EntryKind, Manifest, ManifestEntry},
    materialize::reset_to_installed,
    plan::{join_os_path, plan_direct_commit, DirectPlan},
    scan::is_clean_against_manifest,
};
use crate::store::{BoundWorkspace, CommitFailure, CommitOptions, CommitSuccess};
use layerfs_content::{filesystem::FilesystemRootId, ObjectId};
use layerfs_os::process::{volume_mod_stamp, VolModStamp};
use layerfs_protocol::daemon::{DirtyReport, MountWork, WorkspaceToken};
use std::{
    fmt, fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{SystemTime, UNIX_EPOCH},
};

struct ApfsState {
    manifest: Manifest,
    base_root: ObjectId,
    clean_commit_root: Option<ObjectId>,
    clean_vol: Option<VolModStamp>,
    search_since: Option<(i64, u32)>,
    commit_pre_vol: Option<VolModStamp>,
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
        capture_clean_vol: bool,
    ) -> Self {
        let clean_vol = if capture_clean_vol {
            volume_mod_stamp(&mount_point).ok()
        } else {
            None
        };
        let search_since = compute_search_since(&manifest);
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
                clean_vol,
                search_since,
                commit_pre_vol: None,
            }),
            syncs: AtomicU64::new(0),
        }
    }

    fn is_vol_clean(&self, state: &ApfsState) -> bool {
        let Some(expected) = state.clean_vol else {
            return false;
        };
        volume_mod_stamp(&self.mount_point).ok() == Some(expected)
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
        let mut state = self
            .state
            .lock()
            .map_err(|_| "apfs state lock poisoned".to_owned())?;
        if self.is_vol_clean(&state) {
            self.syncs.fetch_add(1, Ordering::Relaxed);
            return Ok(DirectPlan::Unchanged);
        }
        let pre_vol = volume_mod_stamp(&self.mount_point).ok();
        let plan = plan_direct_commit(
            &self.mount_point,
            &state.manifest,
            state.search_since,
            workspace,
        )?;
        state.commit_pre_vol = pre_vol;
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
                let scratch_root = self
                    .image_path
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(std::env::temp_dir);
                let res = workspace.commit_direct(options, true, move |ctx, consumer| {
                    produce_direct_root(&work_dir, &scratch_root, &change_plan, ctx, consumer)
                })?;

                // If fast-forward published, advance Manifest in place (refreshing
                // ctimes on any `chmod 000` files/dirs whose perms were briefly toggled).
                if res.replaced.is_none() {
                    if let Some(layerfs_history::CommitOutcome::Committed { ref record, .. }) =
                        res.history
                    {
                        let toggled = refresh_toggled_entries(
                            &self.mount_point,
                            &temp_dirs,
                            &mut next_manifest,
                        );
                        let post_vol = volume_mod_stamp(&self.mount_point).ok();
                        let search_since = compute_search_since(&next_manifest);
                        if let Ok(mut state) = self.state.lock() {
                            let pre_vol = state.commit_pre_vol.take();
                            state.clean_vol =
                                if !toggled && post_vol.is_some() && post_vol == pre_vol {
                                    post_vol
                                } else {
                                    None
                                };
                            state.search_since = search_since;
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
        if self.is_vol_clean(&state) {
            return Ok(ApfsDiffSummary::empty());
        }
        diff_live(&self.mount_point, &state.manifest, state.search_since)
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
        let vol_clean = self.is_vol_clean(&state);
        build_dirty_report(
            token,
            &self.mount_point,
            &state.manifest,
            state.search_since,
            vol_clean,
            overlay,
        )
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
        if !manifest.entries.contains_key(b".fseventsd".as_slice()) {
            strip_macos_fseventsd(&self.mount_point);
        }
        state.clean_vol = volume_mod_stamp(&self.mount_point).ok();
        state.search_since = compute_search_since(&manifest);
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
    /// Skips promotion for lazy HTTP+Shadow mounts and skips the tree scan
    /// completely (`0.015 ms`) when `volstat` matches the clean stamp.
    pub(crate) fn prepare_promote_before_detach(&self) -> Option<(ObjectId, Manifest)> {
        if self.lazy_server.is_some() {
            return None;
        }
        let state = self.state.lock().ok()?;
        let root = state.clean_commit_root?;
        if self.cache.has_cached_root(root) {
            return None;
        }
        if self.is_vol_clean(&state)
            || is_clean_against_manifest(&self.mount_point, &state.manifest).unwrap_or(false)
        {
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

fn compute_search_since(manifest: &Manifest) -> Option<(i64, u32)> {
    let max_c = manifest.max_ctime();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    let now_ts = (now.as_secs() as i64, now.subsec_nanos());
    if now_ts <= max_c {
        return None;
    }
    let next = if max_c.1 >= 999_999_999 {
        (max_c.0.saturating_add(1), 0)
    } else {
        (max_c.0, max_c.1 + 1)
    };
    Some(next)
}

fn refresh_toggled_entries(
    work_dir: &Path,
    temp_dirs: &[Vec<u8>],
    manifest: &mut Manifest,
) -> bool {
    let mut toggled = false;
    for rel in temp_dirs {
        if let Some(entry) = manifest.entries.get_mut(rel) {
            if entry.kind == EntryKind::Dir && entry.mode & 0o100 == 0 {
                toggled = true;
                let full = join_os_path(work_dir, rel);
                if let Ok(meta) = fs::symlink_metadata(&full) {
                    *entry = ManifestEntry::from_meta(entry.serial, EntryKind::Dir, &meta, None);
                }
            }
        }
    }
    for (rel, entry) in manifest.entries.iter_mut() {
        if entry.kind == EntryKind::File && entry.mode & 0o400 == 0 {
            toggled = true;
            let full = join_os_path(work_dir, rel);
            if let Ok(meta) = fs::symlink_metadata(&full) {
                *entry = ManifestEntry::from_meta(entry.serial, EntryKind::File, &meta, None);
            }
        }
    }
    toggled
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
