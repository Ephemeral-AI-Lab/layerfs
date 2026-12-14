//! First mount of an unseen tree over NFSv3, then an APFSX image of that
//! tree for the mounts after it.
//!
//! A cold mount of a multi-directory root that no parked volume, cached
//! image, or in-memory primed lazy backing serves pays, before Ready, the whole
//! APFSX synthesis plus one `DiskImages2` attach and container probe. When the
//! daemon enables it ([`ApfsCache::enable_cold_nfs`], production startup only),
//! such a root (with no SQLite WAL database regular files at root) is mounted
//! over the loopback NFSv3 export instead, whose mount reads nothing ahead.
//!
//! Background priming uses one low-QoS debounced worker that waits a short
//! quiet window ([`PRIME_QUIET_WINDOW`]) before reading the Store so short
//! one-shot `Exec`/`Commit` calls and tight mount-commit-unmount loops pay
//! zero background CPU/SQLite/SSD contention. Sustained mounts (or a second
//! mount of the same root in the same daemon) synthesize and promote roots up
//! to [`LOCAL_SYNTH_MAX_BYTES`] into `apfs-cache/roots/` and retain larger
//! roots in a 1-entry in-memory `PrimedLazy` cache keyed by content identity.
use super::{
    image::{content_cache_key, ApfsCache, DetachOutcome, PrimedLazy},
    materialize::materialize_root,
    synth::{open_aux_pool, synthesize_root, SynthOutcome, LOCAL_SYNTH_MAX_BYTES},
};
use crate::store::BoundWorkspace;
use layerfs_content::ObjectId;
use std::{
    collections::{HashSet, VecDeque},
    fs,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex, Weak,
    },
    time::{Duration, Instant},
};

/// How long a daemon that ends (normal close or `SIGTERM`) waits for running
/// primings; a forced stop's `SIGKILL` ends them without waiting.
pub(crate) const EXIT_WAIT: Duration = Duration::from_secs(3);
/// Independent read-only Store connections one priming opens.
const PRIME_READERS: usize = 2;
/// Quiet delay before priming a first-seen root so short one-shot commands
/// and rapid commit loops suffer zero SQLite/CPU/SSD contention.
const PRIME_QUIET_WINDOW: Duration = Duration::from_millis(150);
/// Unseen multi-directory roots at or below both bounds mount directly on
/// APFSX instead of falling back to cold NFSv3 on first mount.
const COLD_NFS_MIN_INODES: u64 = 4_096;
const COLD_NFS_MIN_BYTES: u64 = 32 * 1024 * 1024;
const MAX_SEEN_ROOTS: usize = 64;
const MAX_FAILED_ROOTS: usize = 64;

pub(crate) enum ColdNfsRoute {
    Apfs,
    ColdNfsPrime {
        cache_key: ObjectId,
        root_serial: u64,
        base_logical: Option<u64>,
    },
    IncompatibleNfs {
        root_serial: u64,
    },
}

enum PrimeError {
    Permanent(String),
    Transient(String),
}

struct PendingPrime {
    workspace: Arc<BoundWorkspace>,
    cache_key: ObjectId,
    base_logical: Option<u64>,
    ready_at: Instant,
}

struct RetainedPrime {
    cache_key: ObjectId,
    mount_point: PathBuf,
    dev_node: String,
    image_path: PathBuf,
    helper_wait: Duration,
}

#[derive(Default)]
struct PrimerState {
    pending: Option<PendingPrime>,
    running: HashSet<ObjectId>,
    seen: HashSet<ObjectId>,
    failed: VecDeque<ObjectId>,
    retained: Vec<RetainedPrime>,
    closing: bool,
    worker_alive: bool,
}

/// The cold-NFS switch and debounced background priming coordinator.
#[derive(Default)]
pub(crate) struct Primer {
    enabled: AtomicBool,
    state: Mutex<PrimerState>,
    cv: Condvar,
    hook: Mutex<Option<u64>>,
}

impl Primer {
    fn is_closing(&self) -> bool {
        self.state.lock().map(|s| s.closing).unwrap_or(true)
    }

    fn retain_mount(&self, item: RetainedPrime) {
        if let Ok(mut state) = self.state.lock() {
            state.retained.push(item);
        }
    }

    fn has_retained(&self, cache_key: ObjectId) -> bool {
        self.state.lock().is_ok_and(|state| {
            state
                .retained
                .iter()
                .any(|item| item.cache_key == cache_key)
        })
    }

    pub(crate) fn reap_retained(&self) {
        let items = {
            let Ok(mut state) = self.state.lock() else {
                return;
            };
            if state.retained.is_empty() {
                return;
            }
            std::mem::take(&mut state.retained)
        };
        let mut kept = Vec::new();
        for item in items {
            if !try_detach_retained(&item) {
                kept.push(item);
            }
        }
        if !kept.is_empty() {
            if let Ok(mut state) = self.state.lock() {
                state.retained.extend(kept);
            }
        }
    }

    /// Cancels any unstarted debounced prime and waits at most `limit` for
    /// an already-running priming to finish cleanly.
    pub(crate) fn wait_idle(&self, limit: Duration) {
        let deadline = Instant::now() + limit;
        if let Ok(mut state) = self.state.lock() {
            state.closing = true;
            state.pending = None;
            self.cv.notify_all();
            while !state.running.is_empty() {
                let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                    drop(state);
                    self.reap_retained();
                    return;
                };
                match self.cv.wait_timeout(state, left) {
                    Ok((guard, _)) => state = guard,
                    Err(_) => {
                        self.reap_retained();
                        return;
                    }
                }
            }
        }
        self.reap_retained();
    }

    /// Registers, once, the `SIGTERM` hook that waits for running primings.
    fn ensure_hook(self: &Arc<Self>) {
        let Ok(mut slot) = self.hook.lock() else {
            return;
        };
        if slot.is_none() {
            let weak: Weak<Primer> = Arc::downgrade(self);
            *slot = Some(layerfs_os::process::register_term_cleanup(Box::new(
                move || {
                    if let Some(primer) = weak.upgrade() {
                        primer.wait_idle(EXIT_WAIT);
                    }
                },
            )));
        }
    }
}

impl Drop for Primer {
    fn drop(&mut self) {
        if let Some(id) = self.hook.get_mut().ok().and_then(Option::take) {
            layerfs_os::process::unregister_term_cleanup(id);
        }
        self.reap_retained();
    }
}

fn try_detach_retained(item: &RetainedPrime) -> bool {
    let unmounted = match layerfs_os::process::unmount_path(&item.mount_point, false) {
        Ok(()) => true,
        Err(err) => matches!(
            err.raw_os_error(),
            Some(nix::libc::EINVAL | nix::libc::ENOENT)
        ),
    };
    if !unmounted {
        return false;
    }
    if layerfs_os::process::detach_disk(&item.dev_node, false, item.helper_wait).is_err() {
        return false;
    }
    let _ = fs::remove_dir(&item.mount_point);
    if !item.image_path.as_os_str().is_empty() {
        let _ = fs::remove_file(&item.image_path);
    }
    true
}

impl ApfsCache {
    /// Mounts unseen multi-directory roots over NFSv3 first ([module docs](self)).
    pub(crate) fn enable_cold_nfs(&self) {
        self.primer.enabled.store(true, Ordering::Release);
    }

    /// Waits at most [`EXIT_WAIT`] for this daemon's running primings.
    pub(crate) fn wait_priming(&self) {
        self.primer.wait_idle(EXIT_WAIT);
    }

    /// Decides whether `workspace` mounts directly on APFSX, mounts over cold
    /// NFSv3 while queueing background priming (large unseen DB-free `General`
    /// roots above `COLD_NFS_MIN_BYTES` or `COLD_NFS_MIN_INODES`), or routes
    /// straight to NFSv3 without priming (already recorded as incompatible).
    pub(crate) fn cold_nfs_route(&self, workspace: &BoundWorkspace) -> ColdNfsRoute {
        if !self.primer.enabled.load(Ordering::Acquire) {
            return ColdNfsRoute::Apfs;
        }
        let Ok(operation) = workspace.operation() else {
            return ColdNfsRoute::Apfs;
        };
        let Ok(base) = operation.workspace().base() else {
            return ColdNfsRoute::Apfs;
        };
        let cache_key = content_cache_key(&base);
        let serial = base.root().root_inode().serial();
        if self.is_prime_failed(cache_key) {
            return ColdNfsRoute::IncompatibleNfs {
                root_serial: serial,
            };
        }
        if self.pool().has_parked(cache_key)
            || self.has_cached_root(cache_key)
            || self.has_primed_lazy(cache_key)
            || self.has_wal_root(cache_key)
        {
            return ColdNfsRoute::Apfs;
        }
        let base_logical = workspace.base_logical();
        let inode_count = inode_table_count(&base, operation.ports());
        let exceeds_threshold = base_logical.is_none_or(|n| n > COLD_NFS_MIN_BYTES)
            || inode_count.is_none_or(|n| n > COLD_NFS_MIN_INODES);
        if !exceeds_threshold {
            return ColdNfsRoute::Apfs;
        }
        let (kind, has_wal) = classify_flat_root(&base, serial, operation.ports(), true);
        if !matches!(kind, FlatRootKind::General) || has_wal {
            return ColdNfsRoute::Apfs;
        }
        ColdNfsRoute::ColdNfsPrime {
            cache_key,
            root_serial: serial,
            base_logical,
        }
    }

    pub(crate) fn is_prime_failed(&self, cache_key: ObjectId) -> bool {
        self.primer
            .state
            .lock()
            .is_ok_and(|state| state.failed.contains(&cache_key))
    }

    pub(crate) fn mark_prime_failed(&self, cache_key: ObjectId) {
        if let Ok(mut state) = self.primer.state.lock() {
            if !state.failed.contains(&cache_key) {
                if state.failed.len() >= MAX_FAILED_ROOTS {
                    state.failed.pop_front();
                }
                state.failed.push_back(cache_key);
            }
        }
    }

    /// Enqueues debounced background priming of a freshly committed root from
    /// clean Store content so a remount after commit stays on warm APFSX.
    pub(crate) fn prime_after_commit(&self, workspace: &Arc<BoundWorkspace>, base_logical: u64) {
        if !self.primer.enabled.load(Ordering::Acquire) {
            return;
        }
        let Ok(operation) = workspace.operation() else {
            return;
        };
        let Ok(base) = operation.workspace().base() else {
            return;
        };
        let cache_key = content_cache_key(&base);
        if self.has_cached_root(cache_key) || self.has_primed_lazy(cache_key) {
            return;
        }
        self.enqueue_prime(workspace.clone(), cache_key, Some(base_logical), true);
    }

    /// Enqueues debounced background priming of `cache_key` (superseding any
    /// still-waiting unstarted prime so tight commit loops do zero wasted work).
    pub(crate) fn prime(
        &self,
        workspace: Arc<BoundWorkspace>,
        cache_key: ObjectId,
        base_logical: Option<u64>,
    ) {
        self.enqueue_prime(workspace, cache_key, base_logical, false);
    }

    fn enqueue_prime(
        &self,
        workspace: Arc<BoundWorkspace>,
        cache_key: ObjectId,
        base_logical: Option<u64>,
        always_quiet: bool,
    ) {
        let should_spawn = {
            let Ok(mut state) = self.primer.state.lock() else {
                return;
            };
            if state.closing
                || state.running.contains(&cache_key)
                || state.failed.contains(&cache_key)
            {
                return;
            }
            if state.seen.len() >= MAX_SEEN_ROOTS {
                state.seen.clear();
            }
            let seen_before = !state.seen.insert(cache_key);
            let delay = if always_quiet || !seen_before {
                PRIME_QUIET_WINDOW
            } else {
                Duration::ZERO
            };
            state.pending = Some(PendingPrime {
                workspace,
                cache_key,
                base_logical,
                ready_at: Instant::now() + delay,
            });
            self.primer.cv.notify_all();
            if state.worker_alive {
                false
            } else {
                state.worker_alive = true;
                true
            }
        };
        if !should_spawn {
            return;
        }
        Primer::ensure_hook(&self.primer);
        let cache = self.clone();
        let spawned = std::thread::Builder::new()
            .name("layerfs-apfs-prime".into())
            .spawn(move || {
                layerfs_os::process::utility_qos_this_thread();
                cache.prime_worker_loop();
            });
        if spawned.is_err() {
            if let Ok(mut state) = self.primer.state.lock() {
                state.worker_alive = false;
                state.pending = None;
                self.primer.cv.notify_all();
            }
        }
    }

    fn prime_worker_loop(&self) {
        loop {
            let job = {
                let Ok(mut state) = self.primer.state.lock() else {
                    return;
                };
                loop {
                    if state.closing {
                        state.pending = None;
                        state.worker_alive = false;
                        self.primer.cv.notify_all();
                        drop(state);
                        self.primer.reap_retained();
                        return;
                    }
                    let Some(ready_at) = state.pending.as_ref().map(|p| p.ready_at) else {
                        state.worker_alive = false;
                        self.primer.cv.notify_all();
                        return;
                    };
                    let now = Instant::now();
                    if now < ready_at {
                        match self.primer.cv.wait_timeout(state, ready_at - now) {
                            Ok((guard, _)) => state = guard,
                            Err(_) => return,
                        }
                        continue;
                    }
                    let next = state.pending.take().expect("checked above");
                    if state.running.contains(&next.cache_key)
                        || state.failed.contains(&next.cache_key)
                        || self.has_cached_root(next.cache_key)
                        || self.has_primed_lazy(next.cache_key)
                    {
                        continue;
                    }
                    state.running.insert(next.cache_key);
                    break next;
                }
            };

            let permanent_fail =
                match self.prime_once(&job.workspace, job.cache_key, job.base_logical) {
                    Ok(()) => false,
                    Err(PrimeError::Permanent(detail)) => {
                        eprintln!("LAYERFS_APFS_PRIME skipped: {detail}");
                        true
                    }
                    Err(PrimeError::Transient(detail)) => {
                        eprintln!("LAYERFS_APFS_PRIME skipped: {detail}");
                        false
                    }
                };
            drop(job.workspace);
            if let Ok(mut state) = self.primer.state.lock() {
                state.running.remove(&job.cache_key);
                if permanent_fail && !state.failed.contains(&job.cache_key) {
                    if state.failed.len() >= MAX_FAILED_ROOTS {
                        state.failed.pop_front();
                    }
                    state.failed.push_back(job.cache_key);
                }
                self.primer.cv.notify_all();
            }
        }
    }

    fn prime_once(
        &self,
        workspace: &BoundWorkspace,
        cache_key: ObjectId,
        base_logical: Option<u64>,
    ) -> Result<(), PrimeError> {
        // The control reader: this Workspace may unmount while priming reads.
        let operation = workspace
            .control_operation()
            .map_err(|error| PrimeError::Transient(format!("operation: {error:?}")))?;
        let base = operation
            .workspace()
            .base()
            .map_err(|error| PrimeError::Transient(format!("base: {error:?}")))?;
        if content_cache_key(&base) != cache_key {
            return Err(PrimeError::Transient(
                "the Workspace base changed".to_owned(),
            ));
        }
        let serial = base.root().root_inode().serial();
        if !matches!(
            classify_flat_root(&base, serial, operation.ports(), false).0,
            FlatRootKind::General
        ) {
            return Ok(());
        }
        let aux = open_aux_pool(workspace, PRIME_READERS);
        let base_logical = base_logical.or_else(|| workspace.base_logical());
        let use_64g = base_logical.unwrap_or(0) > 14 * 1024 * 1024 * 1024;
        let (mut template_path, template) = if use_64g {
            self.load_64g_template().map_err(PrimeError::Transient)?
        } else {
            self.load_template().map_err(PrimeError::Transient)?
        };
        let mut outcome = synthesize_root(
            &template,
            &base,
            &aux,
            operation.ports(),
            LOCAL_SYNTH_MAX_BYTES,
        )
        .map_err(PrimeError::Transient)?;
        if matches!(outcome, SynthOutcome::NeedsLargerTemplate) && !use_64g {
            let (p64, t64) = self.load_64g_template().map_err(PrimeError::Transient)?;
            template_path = p64;
            outcome = synthesize_root(&t64, &base, &aux, operation.ports(), LOCAL_SYNTH_MAX_BYTES)
                .map_err(PrimeError::Transient)?;
        }
        let image = match outcome {
            SynthOutcome::Synthesized(image) => image,
            SynthOutcome::NeedsLargerTemplate => {
                return Err(PrimeError::Permanent(
                    "root exceeds 64 GiB synthetic template capacity".to_owned(),
                ));
            }
            SynthOutcome::Unsupported(reason) => {
                if reason.can_materialize()
                    && base_logical.is_some_and(|n| n <= LOCAL_SYNTH_MAX_BYTES)
                {
                    return self.materialize_prime(&base, operation.ports(), cache_key);
                }
                return Err(PrimeError::Permanent(format!("root is {}", reason.label())));
            }
        };
        if !image.prefers_local_raw() {
            self.remember_primed_lazy(
                cache_key,
                PrimedLazy {
                    backing: Arc::new(image.backing),
                    manifest: Arc::new(image.manifest),
                    lazy_oracle: image.lazy_oracle.map(Arc::new),
                },
            );
            return Ok(());
        }
        let path = self
            .prime_image_path(cache_key)
            .map_err(|error| PrimeError::Transient(format!("work directory: {error}")))?;
        if let Err(detail) = image.write_local_raw(&template_path, &path, &aux, operation.ports()) {
            let _ = fs::remove_file(&path);
            return Err(PrimeError::Transient(detail));
        }
        self.promote_clean_image(&path, &Arc::new(image.manifest), cache_key);
        Ok(())
    }

    fn materialize_prime(
        &self,
        base: &layerfs_vfs::BaseView,
        ports: &crate::store::StorePorts,
        cache_key: ObjectId,
    ) -> Result<(), PrimeError> {
        if self.has_cached_root(cache_key) {
            return Ok(());
        }
        if self.primer.is_closing() {
            return Err(PrimeError::Transient("daemon closing".to_owned()));
        }
        self.primer.reap_retained();
        if self.primer.has_retained(cache_key) {
            return Err(PrimeError::Transient(
                "previous prime mount is still busy".to_owned(),
            ));
        }
        let tpl_path = self.ensure_template().map_err(PrimeError::Transient)?;
        let img_path = self
            .prime_image_path(cache_key)
            .map_err(|e| PrimeError::Transient(format!("work directory: {e}")))?;
        let mnt_dir = self
            .prime_mount_path(cache_key)
            .map_err(|e| PrimeError::Transient(format!("work directory: {e}")))?;
        let _ = fs::remove_dir(&mnt_dir);
        fs::create_dir_all(&mnt_dir)
            .map_err(|e| PrimeError::Transient(format!("prime mount dir: {e}")))?;
        let (dev_node, vol_dev) = match self.attach_local(&tpl_path, &img_path) {
            Ok(pair) => pair,
            Err(detail) => {
                let _ = fs::remove_dir(&mnt_dir);
                return Err(PrimeError::Transient(detail));
            }
        };
        if let Err(detail) = self.mount_volume(&vol_dev, &mnt_dir, true) {
            if self.eject_device(&dev_node, false).is_ok() {
                let _ = fs::remove_dir(&mnt_dir);
                let _ = fs::remove_file(&img_path);
            } else {
                self.primer.retain_mount(RetainedPrime {
                    cache_key,
                    mount_point: mnt_dir,
                    dev_node,
                    image_path: img_path,
                    helper_wait: self.helper_wait,
                });
            }
            return Err(PrimeError::Transient(detail));
        }
        let mat_res = materialize_root(base, ports, &mnt_dir);
        let detach = self.detach_image(&mnt_dir, &dev_node, false);
        if !matches!(detach, DetachOutcome::Detached) {
            self.primer.retain_mount(RetainedPrime {
                cache_key,
                mount_point: mnt_dir,
                dev_node,
                image_path: img_path,
                helper_wait: self.helper_wait,
            });
            return Err(PrimeError::Transient(format!(
                "prime materialize detach: {detach:?}"
            )));
        }
        let _ = fs::remove_dir(&mnt_dir);
        let manifest = match mat_res {
            Ok(manifest) => manifest,
            Err(detail) => {
                let _ = fs::remove_file(&img_path);
                let msg = format!("materialize fallback: {detail}");
                return Err(if self.primer.is_closing() {
                    PrimeError::Transient(msg)
                } else {
                    PrimeError::Permanent(msg)
                });
            }
        };
        self.promote_clean_image(&img_path, &Arc::new(manifest), cache_key);
        Ok(())
    }
}

pub(super) enum FlatRootKind {
    Empty,
    Tiny16k,
    General,
}

const SUBDIR_WAL_SCAN_MAX_INODES: u64 = 4096;

pub(super) fn is_sqlite_or_wal_name(name: &[u8]) -> bool {
    name.ends_with(b"-wal")
        || name.ends_with(b"-shm")
        || name.ends_with(b".db")
        || name.ends_with(b".sqlite")
        || name.ends_with(b".sqlite3")
}

fn inode_table_count(
    base: &layerfs_vfs::BaseView,
    ports: &crate::store::StorePorts,
) -> Option<u64> {
    use layerfs_content::AuthenticatedObjects;
    let canonical = ports.read_canonical(base.root().inode_table()).ok()?;
    let page = layerfs_content::filesystem::tree::inode::decode_inode_page(&canonical).ok()?;
    Some(page.subtree_count())
}

fn subdirs_have_wal(
    base: &layerfs_vfs::BaseView,
    start_dirs: &[u64],
    ports: &crate::store::StorePorts,
    max_inodes: u64,
) -> bool {
    let Some(count) = inode_table_count(base, ports) else {
        return false;
    };
    if count > max_inodes {
        return false;
    }
    let mut queue: VecDeque<u64> = start_dirs.iter().copied().collect();
    let mut seen: HashSet<u64> = start_dirs.iter().copied().collect();
    let mut visited_entries: u64 = 0;
    while let Some(dir_serial) = queue.pop_front() {
        let mut after: Option<Vec<u8>> = None;
        loop {
            let Ok(page) = base.list_after_bytes(dir_serial, after.as_deref(), 512, 65_536) else {
                return false;
            };
            if page.entries.is_empty() {
                break;
            }
            visited_entries = visited_entries.saturating_add(page.entries.len() as u64);
            if visited_entries > max_inodes.saturating_mul(2) {
                return false;
            }
            let serials: Vec<u64> = page.entries.iter().map(|(_, s)| *s).collect();
            for (entry_chunk, serial_chunk) in page.entries.chunks(256).zip(serials.chunks(256)) {
                let Ok(inodes) = base.values(serial_chunk) else {
                    return false;
                };
                for ((name, serial), inode_opt) in entry_chunk.iter().zip(inodes) {
                    let Some(inode) = inode_opt else {
                        continue;
                    };
                    match inode.kind {
                        layerfs_content::inode_leaf::InodeKind::Directory => {
                            if seen.insert(*serial) {
                                queue.push_back(*serial);
                            }
                        }
                        layerfs_content::inode_leaf::InodeKind::RegularFile => {
                            if is_sqlite_or_wal_name(name.as_str().as_bytes()) {
                                return true;
                            }
                        }
                        layerfs_content::inode_leaf::InodeKind::Symlink => {}
                    }
                }
            }
            after = page.continuation.map(|n| n.as_str().as_bytes().to_vec());
            if after.is_none() {
                break;
            }
        }
    }
    false
}

fn any_regular_file(base: &layerfs_vfs::BaseView, serials: &[u64]) -> bool {
    for chunk in serials.chunks(256) {
        let Ok(inodes) = base.values(chunk) else {
            return false;
        };
        if inodes.into_iter().flatten().any(|inode| {
            matches!(
                inode.kind,
                layerfs_content::inode_leaf::InodeKind::RegularFile
            )
        }) {
            return true;
        }
    }
    false
}

pub(super) fn classify_flat_root(
    base: &layerfs_vfs::BaseView,
    root_serial: u64,
    ports: &crate::store::StorePorts,
    check_wal: bool,
) -> (FlatRootKind, bool) {
    let limit = if check_wal { 512 } else { 17 };
    let byte_limit = if check_wal { 65_536 } else { 8192 };
    let Ok(page) = base.list_after_bytes(root_serial, None, limit, byte_limit) else {
        return (FlatRootKind::General, false);
    };
    if page.entries.is_empty() {
        return (FlatRootKind::Empty, false);
    }
    if page.entries.len() <= 16 && page.continuation.is_none() {
        let serials: Vec<u64> = page.entries.iter().map(|(_, s)| *s).collect();
        let Ok(inodes) = base.values(&serials) else {
            return (FlatRootKind::General, false);
        };
        let mut has_wal = false;
        let mut dir_serials = Vec::new();
        let mut file_roots = Vec::new();
        for ((name, serial), entry) in page.entries.iter().zip(inodes) {
            let Some(inode) = entry else {
                return (FlatRootKind::General, has_wal);
            };
            match inode.kind {
                layerfs_content::inode_leaf::InodeKind::Directory => dir_serials.push(*serial),
                layerfs_content::inode_leaf::InodeKind::RegularFile => {
                    if check_wal && is_sqlite_or_wal_name(name.as_str().as_bytes()) {
                        has_wal = true;
                    }
                    file_roots.push(inode.content_root);
                }
                layerfs_content::inode_leaf::InodeKind::Symlink => {}
            }
        }
        if !dir_serials.is_empty() {
            let found_wal = has_wal
                || (check_wal
                    && subdirs_have_wal(base, &dir_serials, ports, SUBDIR_WAL_SCAN_MAX_INODES));
            return (FlatRootKind::General, found_wal);
        }
        if file_roots.is_empty() {
            return (FlatRootKind::Tiny16k, has_wal);
        }
        let Ok(lengths) = ports.file_lengths(&file_roots) else {
            return (FlatRootKind::General, has_wal);
        };
        let total: u64 = lengths
            .into_iter()
            .fold(0u64, |acc, n| acc.saturating_add(n));
        let kind = if total <= 1024 * 1024 {
            FlatRootKind::Tiny16k
        } else {
            FlatRootKind::General
        };
        return (kind, has_wal);
    }
    if !check_wal {
        return (FlatRootKind::General, false);
    }
    let mut candidates: Vec<u64> = page
        .entries
        .iter()
        .filter(|(name, _)| is_sqlite_or_wal_name(name.as_str().as_bytes()))
        .map(|(_, s)| *s)
        .collect();
    if candidates.len() >= 64 {
        if any_regular_file(base, &candidates) {
            return (FlatRootKind::General, true);
        }
        candidates.clear();
    }
    let mut after = page.continuation.map(|n| n.as_str().as_bytes().to_vec());
    while let Some(cursor) = after {
        let Ok(next) = base.list_after_bytes(root_serial, Some(&cursor), 512, 65_536) else {
            break;
        };
        if next.entries.is_empty() {
            break;
        }
        for (name, serial) in &next.entries {
            if is_sqlite_or_wal_name(name.as_str().as_bytes()) {
                candidates.push(*serial);
            }
        }
        if candidates.len() >= 64 {
            if any_regular_file(base, &candidates) {
                return (FlatRootKind::General, true);
            }
            candidates.clear();
        }
        after = next.continuation.map(|n| n.as_str().as_bytes().to_vec());
    }
    let root_has_wal = any_regular_file(base, &candidates);
    let has_wal =
        root_has_wal || subdirs_have_wal(base, &[root_serial], ports, SUBDIR_WAL_SCAN_MAX_INODES);
    (FlatRootKind::General, has_wal)
}
