//! Live state and control hooks for a mounted macOS APFSX ASIF Workspace.
use super::{
    image::{strip_macos_fseventsd, ApfsCache, DetachOutcome},
    manifest::Manifest,
    materialize::reset_to_installed,
    sync::{is_clean_against_manifest, sync_to_overlay},
};
use crate::store::BoundWorkspace;
use layerfs_content::ObjectId;
use layerfs_protocol::daemon::MountWork;
use std::{
    fmt, fs,
    path::PathBuf,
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

/// One mounted macOS APFSX ASIF Workspace owned by `Exported`.
pub(crate) struct ApfsExport {
    dev_node: String,
    mount_point: PathBuf,
    image_path: PathBuf,
    cache: Arc<ApfsCache>,
    state: Mutex<ApfsState>,
    syncs: AtomicU64,
}

impl ApfsExport {
    pub(crate) fn new(
        dev_node: String,
        mount_point: PathBuf,
        image_path: PathBuf,
        cache: Arc<ApfsCache>,
        base_root: ObjectId,
        manifest: Manifest,
    ) -> Self {
        Self {
            dev_node,
            mount_point,
            image_path,
            cache,
            state: Mutex::new(ApfsState {
                manifest,
                base_root,
                clean_commit_root: None,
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

    /// Synchronizes all uncommitted APFSX modifications into the Workspace's
    /// overlay before `status`, `dirty`, `list_changes`, or `commit`.
    pub(crate) fn sync_to_overlay(&self, workspace: &BoundWorkspace) -> Result<bool, String> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| "apfs state lock poisoned".to_owned())?;
        let changed = sync_to_overlay(&self.mount_point, workspace, &mut state.manifest)?;
        if changed {
            state.clean_commit_root = None;
        }
        self.syncs.fetch_add(1, Ordering::Relaxed);
        Ok(changed)
    }

    /// Marks `new_root` as committed cleanly on this APFSX image so an
    /// unmodified detach can promote the image into the base-image cache.
    pub(crate) fn note_committed(&self, new_root: ObjectId) {
        if let Ok(mut state) = self.state.lock() {
            state.base_root = new_root;
            state.clean_commit_root = Some(new_root);
        }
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
        let manifest = reset_to_installed(&base, &self.mount_point)?;
        if !manifest.entries.contains_key(b".fseventsd".as_slice()) {
            strip_macos_fseventsd(&self.mount_point);
        }
        state.manifest = manifest;
        state.base_root = installed;
        state.clean_commit_root = Some(installed);
        Ok(())
    }

    /// Checks right before a normal detach whether the mounted tree is still
    /// byte-for-byte identical to the last committed root so its image can be
    /// promoted into the base cache after detach.
    pub(crate) fn prepare_promote_before_detach(&self) -> Option<(ObjectId, Manifest)> {
        let state = self.state.lock().ok()?;
        let root = state.clean_commit_root?;
        if is_clean_against_manifest(&self.mount_point, &state.manifest).unwrap_or(false) {
            Some((root, state.manifest.clone()))
        } else {
            None
        }
    }

    pub(crate) fn detach(&self, force: bool) -> DetachOutcome {
        self.cache
            .detach_image(&self.mount_point, &self.dev_node, force)
    }

    /// Disposes or promotes the detached ASIF image and removes the mount dir
    /// unless it was an explicit adopted `--path` target.
    pub(crate) fn finish_after_detach(&self, promote: Option<(ObjectId, Manifest)>, adopted: bool) {
        match promote {
            Some((root, manifest)) => {
                self.cache
                    .promote_clean_image(&self.image_path, &manifest, root);
            }
            None => {
                let _ = fs::remove_file(&self.image_path);
            }
        }
        if !adopted {
            let _ = fs::remove_dir(&self.mount_point);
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
