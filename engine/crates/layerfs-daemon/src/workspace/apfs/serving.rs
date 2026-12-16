//! Live state and control hooks for a mounted macOS APFSX sparse-raw Workspace.
use super::{
    commit::produce_direct_root,
    ejector::EjectJob,
    image::{content_cache_key, ApfsCache, DetachOutcome},
    inspect::{
        build_dirty_report, diff_live_with_oracle, has_conflict_markers, ApfsDiffSummary,
        OverlayDirtyContext,
    },
    lazy_http::LazyHttpServer,
    manifest::{EntryKind, Manifest, ManifestEntry},
    materialize::reset_to_installed,
    oracle::LazyScanOracle,
    plan::{join_os_path, plan_direct_commit_fast, DirectPlan, ManifestDelta},
    pool::{ParkedVolume, PooledLease},
    prime::is_sqlite_or_wal_name,
    reconcile::reconcile_installed,
    wal_roots::ActiveWalPin,
};
use crate::store::{BoundWorkspace, CommitFailure, CommitOptions, CommitSuccess};
use layerfs_content::{filesystem::FilesystemRootId, ObjectId};
use layerfs_os::process::{volume_mod_stamp, VolModStamp};
use layerfs_protocol::daemon::{DirtyReport, MountWork, WorkspaceToken};
use std::{
    collections::{BTreeMap, HashSet},
    fmt, fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Condvar, Mutex,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

const UNION_CLEAR_DELAY: Duration = Duration::from_millis(12);

pub(crate) struct UnionClearer {
    real_mnt: PathBuf,
    deadline: Instant,
    shared: Arc<(Mutex<(bool, bool)>, Condvar)>, // (paused, done)
    worker: Mutex<Option<JoinHandle<()>>>,
}

fn clear_after_deadline(
    real_mnt: &Path,
    deadline: Instant,
    shared: &(Mutex<(bool, bool)>, Condvar),
) {
    let (lock, cv) = shared;
    let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
    while !state.0 && !state.1 {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            state.1 = true;
            let _ = layerfs_os::process::clear_apfs_union_at(real_mnt);
            return;
        };
        let (guard, res) = cv
            .wait_timeout(state, left)
            .unwrap_or_else(|e| e.into_inner());
        state = guard;
        if res.timed_out() && !state.0 && !state.1 {
            state.1 = true;
            let _ = layerfs_os::process::clear_apfs_union_at(real_mnt);
            return;
        }
    }
}

fn start_union_worker(
    real_mnt: PathBuf,
    deadline: Instant,
    shared: Arc<(Mutex<(bool, bool)>, Condvar)>,
) -> Option<JoinHandle<()>> {
    let (bg_mnt, bg_shared) = (real_mnt.clone(), Arc::clone(&shared));
    std::thread::Builder::new()
        .name("layerfs-apfs-clear-union".into())
        .spawn(move || clear_after_deadline(&bg_mnt, deadline, &bg_shared))
        .ok()
        .or_else(|| {
            clear_after_deadline(&real_mnt, deadline, &shared);
            None
        })
}

impl UnionClearer {
    pub(crate) fn spawn(mount_point: PathBuf) -> Self {
        let real_mnt = fs::canonicalize(&mount_point).unwrap_or(mount_point);
        let deadline = Instant::now() + UNION_CLEAR_DELAY;
        let shared = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let worker = start_union_worker(real_mnt.clone(), deadline, Arc::clone(&shared));
        Self {
            real_mnt,
            deadline,
            shared,
            worker: Mutex::new(worker),
        }
    }

    pub(crate) fn pause(&self) {
        let mut worker = self.worker.lock().unwrap_or_else(|e| e.into_inner());
        self.shared.0.lock().unwrap_or_else(|e| e.into_inner()).0 = true;
        self.shared.1.notify_all();
        if let Some(handle) = worker.take() {
            let _ = handle.join();
        }
    }

    pub(crate) fn resume(&self) {
        let mut worker = self.worker.lock().unwrap_or_else(|e| e.into_inner());
        if worker.is_some() {
            return;
        }
        {
            let mut state = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
            if state.1 {
                return;
            }
            state.0 = false;
        }
        if Instant::now() >= self.deadline {
            clear_after_deadline(&self.real_mnt, self.deadline, &self.shared);
        } else {
            *worker = start_union_worker(
                self.real_mnt.clone(),
                self.deadline,
                Arc::clone(&self.shared),
            );
        }
    }
}

impl Drop for UnionClearer {
    fn drop(&mut self) {
        self.pause();
    }
}

struct ApfsState {
    manifest: Arc<Manifest>,
    pending_deltas: Vec<ManifestDelta>,
    base_root: ObjectId,
    active_wal_pin: Option<ActiveWalPin>,
    base_has_wal: Option<bool>,
    clean_commit_root: Option<ObjectId>,
    pristine_vol_stamp: Option<VolModStamp>,
    desynced: Option<String>,
}

fn is_wal_file_entry(rel: &[u8], kind: EntryKind) -> bool {
    kind == EntryKind::File
        && is_sqlite_or_wal_name(rel.rsplit(|&b| b == b'/').next().unwrap_or(rel))
}

fn manifest_has_wal(manifest: &Manifest) -> bool {
    crate::telemetry::timed::<_, std::convert::Infallible>("apfs.manifest_has_wal", |_| {
        Ok(manifest
            .entries
            .iter()
            .any(|(rel, entry)| is_wal_file_entry(rel, entry.kind)))
    })
    .unwrap_or(false)
}

impl ApfsState {
    fn ensure_manifest(&mut self) -> &Manifest {
        if !self.pending_deltas.is_empty() {
            let man = Arc::make_mut(&mut self.manifest);
            for delta in self.pending_deltas.drain(..) {
                delta.apply_to(man);
            }
        }
        &self.manifest
    }

    fn apply_toggled(&mut self, work_dir: &Path, temp_dirs: &[Vec<u8>], toggled_files: &[Vec<u8>]) {
        if !temp_dirs.is_empty() || !toggled_files.is_empty() {
            let _ = self.ensure_manifest();
            refresh_toggled_entries(
                work_dir,
                temp_dirs,
                toggled_files,
                Arc::make_mut(&mut self.manifest),
            );
        }
    }
}

#[derive(Default)]
pub(crate) struct DetachPlan {
    pub(crate) manifest: Option<Arc<Manifest>>,
    pub(crate) promote_root: Option<ObjectId>,
    pub(crate) park_root: Option<ObjectId>,
    pub(crate) clean_empty_pool: bool,
}

pub(crate) struct ApfsExportInit {
    pub(crate) dev_node: String,
    pub(crate) vol_dev: String,
    pub(crate) mount_point: PathBuf,
    pub(crate) image_path: PathBuf,
    pub(crate) cache: Arc<ApfsCache>,
    pub(crate) lazy_server: Option<Arc<LazyHttpServer>>,
    pub(crate) lazy_oracle: Option<Arc<LazyScanOracle>>,
    pub(crate) pooled: Option<PooledLease>,
    pub(crate) union_clearer: Option<UnionClearer>,
    pub(crate) allow_park: bool,
    pub(crate) pristine_empty_pool: bool,
    pub(crate) pristine_vol_stamp: Option<VolModStamp>,
    pub(crate) base_root: ObjectId,
    pub(crate) active_wal_pin: ActiveWalPin,
    pub(crate) manifest: Arc<Manifest>,
    pub(crate) promote_on_clean: Option<ObjectId>,
}

pub(crate) struct ApfsExport {
    dev_node: String,
    vol_dev: String,
    mount_point: PathBuf,
    image_path: PathBuf,
    cache: Arc<ApfsCache>,
    lazy_server: Option<Arc<LazyHttpServer>>,
    lazy_oracle: Option<Arc<LazyScanOracle>>,
    pooled: Option<PooledLease>,
    union_clearer: Option<UnionClearer>,
    allow_park: bool,
    pristine_empty_pool: bool,
    state: Mutex<ApfsState>,
    syncs: AtomicU64,
}

impl ApfsExport {
    pub(crate) fn new(init: ApfsExportInit) -> Self {
        Self {
            dev_node: init.dev_node,
            vol_dev: init.vol_dev,
            mount_point: init.mount_point,
            image_path: init.image_path,
            cache: init.cache,
            lazy_server: init.lazy_server,
            lazy_oracle: init.lazy_oracle,
            pooled: init.pooled,
            union_clearer: init.union_clearer,
            allow_park: init.allow_park,
            pristine_empty_pool: init.pristine_empty_pool,
            state: Mutex::new(ApfsState {
                manifest: init.manifest,
                pending_deltas: Vec::new(),
                base_root: init.base_root,
                active_wal_pin: Some(init.active_wal_pin),
                base_has_wal: None,
                clean_commit_root: init.promote_on_clean,
                pristine_vol_stamp: init.pristine_vol_stamp,
                desynced: None,
            }),
            syncs: AtomicU64::new(0),
        }
    }

    fn replace_active_wal_pin(&self, new_key: Option<ObjectId>) {
        let new_pin = new_key.map(|k| ActiveWalPin::new(self.cache.clone(), k));
        let old_pin = self
            .state
            .lock()
            .ok()
            .and_then(|mut s| std::mem::replace(&mut s.active_wal_pin, new_pin));
        if let Some(old) = old_pin {
            old.supersede();
        }
    }

    fn is_pristine_clean(&self, state: &ApfsState) -> bool {
        state
            .pristine_vol_stamp
            .is_some_and(|stamp| volume_mod_stamp(&self.mount_point).ok() == Some(stamp))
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

    pub(crate) fn prepare_commit(&self, workspace: &BoundWorkspace) -> Result<DirectPlan, String> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| "apfs state lock poisoned".to_owned())?;
        self.syncs.fetch_add(1, Ordering::Relaxed);
        if let Some(reason) = &state.desynced {
            return Err(format!(
                "the mounted tree is out of sync with its base after a merged install failed \
                 ({reason}); unmount and mount the Workspace again"
            ));
        }
        if self.is_pristine_clean(&state) {
            return Ok(DirectPlan::Unchanged);
        }
        let man = state.ensure_manifest();
        plan_direct_commit_fast(
            &self.mount_point,
            man,
            self.lazy_oracle.as_deref(),
            workspace,
        )
    }

    pub(crate) fn execute_commit(
        &self,
        workspace: &BoundWorkspace,
        options: &CommitOptions,
        plan: DirectPlan,
    ) -> Result<CommitSuccess, Box<CommitFailure>> {
        let work_dir = self.mount_point.clone();
        let DirectPlan::Changed(mut change_plan) = plan else {
            return workspace.commit_direct(options, false, |ctx, _| {
                ObjectId::from_bytes(&ctx.capture.base_root)
                    .map(FilesystemRootId)
                    .map_err(|error| crate::store::CommitError::Content {
                        error,
                        provider: None,
                    })
            });
        };

        let manifest_delta = change_plan.manifest_delta.take();
        let next_full = manifest_delta.is_none().then(|| {
            let full = std::mem::replace(
                &mut change_plan.next_manifest,
                Manifest {
                    root_serial: 0,
                    root_mode: 0,
                    root_mtime_sec: 0,
                    root_mtime_nsec: 0,
                    entries: BTreeMap::new(),
                },
            );
            let has_wal = manifest_has_wal(&full);
            (full, has_wal)
        });
        let (temp_dirs, toggled_files) = (
            change_plan.temp_dirs.clone(),
            change_plan.toggled_files.clone(),
        );
        let delta_has_wal = manifest_delta.as_ref().is_some_and(|d| {
            d.upserted
                .iter()
                .any(|(rel, e)| is_wal_file_entry(rel, e.kind))
        });
        let init_base_has_wal = (manifest_delta.is_some() && !delta_has_wal)
            .then(|| {
                self.state
                    .lock()
                    .ok()
                    .and_then(|s| s.base_has_wal.is_none().then(|| Arc::clone(&s.manifest)))
                    .map(|m| manifest_has_wal(&m))
            })
            .flatten();

        let scratch_root = self
            .image_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(std::env::temp_dir);
        let res = workspace.commit_direct(options, true, move |ctx, consumer| {
            produce_direct_root(&work_dir, &scratch_root, &change_plan, ctx, consumer)
        })?;

        if let Some((shown, _)) = res.replaced {
            if let Ok(mut state) = self.state.lock() {
                if let Some(delta) = manifest_delta {
                    state.pending_deltas.push(delta);
                } else if let Some((full, _)) = next_full {
                    state.pending_deltas.clear();
                    state.manifest = Arc::new(full);
                }
                let _ = state.ensure_manifest();
                state.apply_toggled(&self.mount_point, &temp_dirs, &toggled_files);
                state.base_root = shown;
                state.clean_commit_root = None;
                state.pristine_vol_stamp = None;
            }
            return Ok(res);
        }

        if let Some(layerfs_history::CommitOutcome::Committed { ref record, .. }) = res.history {
            let (mut committed_has_wal, mut rescan_manifest) = (false, None);
            if let Ok(mut state) = self.state.lock() {
                if let Some(delta) = manifest_delta {
                    let mut need_rescan = false;
                    let prior_has_wal = if delta_has_wal {
                        true
                    } else {
                        match (state.base_has_wal, init_base_has_wal) {
                            (Some(has), _) => has,
                            (None, Some(has)) => {
                                has || state.pending_deltas.iter().any(|d| {
                                    d.upserted
                                        .iter()
                                        .any(|(rel, e)| is_wal_file_entry(rel, e.kind))
                                })
                            }
                            (None, None) => {
                                need_rescan = true;
                                false
                            }
                        }
                    };
                    let clears_wal = !delta_has_wal
                        && prior_has_wal
                        && delta.upserted.iter().any(|(rel, e)| {
                            e.kind != EntryKind::File && is_wal_file_entry(rel, EntryKind::File)
                        });
                    state.pending_deltas.push(delta);
                    state.apply_toggled(&self.mount_point, &temp_dirs, &toggled_files);
                    if clears_wal || need_rescan {
                        let _ = state.ensure_manifest();
                        rescan_manifest = Some(Arc::clone(&state.manifest));
                    } else {
                        committed_has_wal = delta_has_wal || prior_has_wal;
                    }
                } else if let Some((full, has_wal)) = next_full {
                    if let Some(ref oracle) = self.lazy_oracle {
                        oracle.disable();
                    }
                    state.pending_deltas.clear();
                    state.manifest = Arc::new(full);
                    state.apply_toggled(&self.mount_point, &temp_dirs, &toggled_files);
                    committed_has_wal = has_wal;
                }
                state.base_root = record.root;
                if rescan_manifest.is_none() {
                    state.base_has_wal = Some(committed_has_wal);
                }
                state.clean_commit_root = None;
                state.pristine_vol_stamp = None;
            }
            if let Some(man) = rescan_manifest {
                committed_has_wal = manifest_has_wal(&man);
                if let Ok(mut state) = self.state.lock() {
                    state.base_has_wal = Some(committed_has_wal);
                }
            }
            let new_wal_key = committed_has_wal
                .then(|| {
                    workspace
                        .operation()
                        .ok()
                        .and_then(|op| op.workspace().base().ok())
                        .map(|base| content_cache_key(&base))
                })
                .flatten();
            self.replace_active_wal_pin(new_wal_key);
            if let Some(key) = new_wal_key {
                self.cache.mark_wal_root(key);
            }
        }
        Ok(res)
    }

    pub(crate) fn diff_summary(&self) -> Result<ApfsDiffSummary, String> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| "apfs state lock poisoned".to_owned())?;
        self.syncs.fetch_add(1, Ordering::Relaxed);
        if self.is_pristine_clean(&state) {
            return Ok(ApfsDiffSummary::empty());
        }
        let man = state.ensure_manifest();
        diff_live_with_oracle(&self.mount_point, man, self.lazy_oracle.as_deref())
    }

    pub(crate) fn dirty_report(
        &self,
        token: WorkspaceToken,
        overlay: OverlayDirtyContext<'_>,
    ) -> Result<Option<DirtyReport>, String> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| "apfs state lock poisoned".to_owned())?;
        self.syncs.fetch_add(1, Ordering::Relaxed);
        if !overlay.has_capture_or_consolidating
            && !overlay.moved
            && overlay.pending.is_none()
            && overlay.dirty_inodes == 0
            && overlay.dirty_entries == 0
            && self.is_pristine_clean(&state)
        {
            return Ok(None);
        }
        let man = state.ensure_manifest();
        build_dirty_report(
            token,
            &self.mount_point,
            man,
            self.lazy_oracle.as_deref(),
            overlay,
        )
    }

    pub(crate) fn lazy_oracle_enabled(&self) -> Option<bool> {
        Some(self.lazy_oracle.as_ref()?.enabled())
    }

    pub(crate) fn has_markers(&self, rel_slash_path: &str) -> bool {
        has_conflict_markers(&self.mount_point, rel_slash_path)
    }

    pub(crate) fn apply_installed(
        &self,
        workspace: &BoundWorkspace,
        shown: ObjectId,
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
        let mut patched = false;
        if state.base_root == shown && state.desynced.is_none() {
            let _ = state.ensure_manifest();
            match reconcile_installed(
                op.ports(),
                shown,
                installed,
                &self.mount_point,
                Arc::make_mut(&mut state.manifest),
            ) {
                Ok(done) => patched = done,
                Err(detail) => {
                    state.desynced = Some(detail.clone());
                    state.clean_commit_root = None;
                    state.pristine_vol_stamp = None;
                    return Err(format!("apfs merged install: {detail}"));
                }
            }
        }
        if !patched {
            let manifest = reset_to_installed(&base, op.ports(), &self.mount_point)?;
            if let Some(ref oracle) = self.lazy_oracle {
                oracle.disable();
            }
            state.pending_deltas.clear();
            state.manifest = Arc::new(manifest);
            state.desynced = None;
        }
        let has_wal = manifest_has_wal(&state.manifest);
        state.base_root = installed;
        state.base_has_wal = Some(has_wal);
        state.clean_commit_root = None;
        state.pristine_vol_stamp = None;
        drop(state);
        let new_wal_key = has_wal.then(|| content_cache_key(&base));
        self.replace_active_wal_pin(new_wal_key);
        if let Some(key) = new_wal_key {
            self.cache.mark_wal_root(key);
        }
        Ok(())
    }

    pub(crate) fn prepare_detach_plan(&self, discard: bool) -> DetachPlan {
        let Ok(state) = self.state.lock() else {
            return DetachPlan::default();
        };
        if self.lazy_server.is_some() || !self.is_pristine_clean(&state) {
            return DetachPlan::default();
        }
        if self.pooled.is_some() {
            return DetachPlan {
                clean_empty_pool: !discard
                    && self.pristine_empty_pool
                    && state.manifest.entries.is_empty(),
                ..DetachPlan::default()
            };
        }
        let promote_root = state
            .clean_commit_root
            .filter(|root| !self.cache.has_cached_root(*root));
        let park_root = (!discard && self.allow_park).then_some(state.base_root);
        if promote_root.is_none() && park_root.is_none() {
            return DetachPlan::default();
        }
        DetachPlan {
            manifest: Some(state.manifest.clone()),
            promote_root,
            park_root,
            clean_empty_pool: false,
        }
    }

    pub(crate) fn is_pooled(&self) -> bool {
        self.pooled.is_some()
    }

    pub(crate) fn resume_union_clear(&self) {
        if let Some(ref uc) = self.union_clearer {
            uc.resume();
        }
    }

    pub(crate) fn detach(
        &self,
        force: bool,
        keep_attached: bool,
        async_eject: bool,
    ) -> DetachOutcome {
        if let Some(ref uc) = self.union_clearer {
            uc.pause();
        }
        let out = if self.pooled.is_some() || (!force && keep_attached) || async_eject {
            self.cache
                .unmount_only_checked(&self.mount_point, Some(&self.vol_dev), force)
        } else {
            self.cache.detach_image_checked(
                &self.mount_point,
                Some(&self.vol_dev),
                &self.dev_node,
                force,
            )
        };
        if matches!(out, DetachOutcome::Detached) && !async_eject {
            if let Some(ref srv) = self.lazy_server {
                srv.stop();
            }
        }
        out
    }

    pub(crate) fn finish_after_detach(
        &self,
        plan: Option<DetachPlan>,
        adopted: bool,
        async_eject_force: Option<bool>,
    ) {
        let old_pin = self
            .state
            .lock()
            .ok()
            .and_then(|mut s| s.active_wal_pin.take());
        drop(old_pin);
        if !adopted {
            let _ = fs::remove_dir(&self.mount_point);
        }
        if let Some(lease) = &self.pooled {
            let clean = plan.as_ref().is_some_and(|p| p.clean_empty_pool);
            self.cache
                .pool()
                .release_empty(lease.clone(), clean, &self.cache);
            return;
        }
        if let Some(force) = async_eject_force {
            self.cache.eject_async(EjectJob {
                dev_node: self.dev_node.clone(),
                force,
                image_path: self.image_path.clone(),
                lazy_server: self.lazy_server.clone(),
            });
            return;
        }
        let Some(DetachPlan {
            manifest: Some(manifest),
            promote_root,
            park_root,
            ..
        }) = plan
        else {
            self.cache.unlink_async(self.image_path.clone());
            return;
        };
        if let Some(park_root) = park_root {
            if let Some(prom) = promote_root {
                self.cache
                    .promote_clean_image(&self.image_path, &manifest, prom, true);
            }
            self.cache.pool().park_clean(
                ParkedVolume {
                    root_id: park_root,
                    dev_node: self.dev_node.clone(),
                    vol_dev: self.vol_dev.clone(),
                    image_path: self.image_path.clone(),
                    manifest,
                },
                &self.cache,
            );
        } else if let Some(root) = promote_root {
            self.cache
                .promote_clean_image(&self.image_path, &manifest, root, false);
        } else {
            self.cache.unlink_async(self.image_path.clone());
        }
    }
}

fn try_refresh_file_ctime(work_dir: &Path, rel: &[u8], entry: &mut ManifestEntry) -> bool {
    let Ok(meta) = fs::symlink_metadata(join_os_path(work_dir, rel)) else {
        return false;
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
        return true;
    }
    false
}

pub fn refresh_toggled_entries(
    work_dir: &Path,
    temp_dirs: &[Vec<u8>],
    toggled_files: &[Vec<u8>],
    manifest: &mut Manifest,
) {
    for rel in temp_dirs {
        if let Some(entry) = manifest
            .entries
            .get_mut(rel)
            .filter(|e| e.kind == EntryKind::Dir && e.mode & 0o100 == 0)
        {
            if let Ok(meta) = fs::symlink_metadata(join_os_path(work_dir, rel)) {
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
    let mut refreshed_inos: HashSet<u64> = HashSet::new();
    for rel in toggled_files {
        if let Some(entry) = manifest
            .entries
            .get_mut(rel)
            .filter(|e| e.kind == EntryKind::File && e.mode & 0o400 == 0)
        {
            if try_refresh_file_ctime(work_dir, rel, entry) {
                refreshed_inos.insert(entry.apfs_ino);
            }
        }
    }
    if !refreshed_inos.is_empty() {
        for (rel, entry) in manifest.entries.iter_mut() {
            if entry.kind == EntryKind::File && refreshed_inos.contains(&entry.apfs_ino) {
                try_refresh_file_ctime(work_dir, rel, entry);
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
