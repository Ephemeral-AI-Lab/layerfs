//! Cold-NFS routing for large unseen roots and debounced background APFSX
//! priming (`apfs-cache/roots/` and `PrimedLazy`).
use super::{
    image::{content_cache_key, ApfsCache, DetachOutcome, PrimedLazy},
    materialize::materialize_root,
    synth::{open_aux_pool, synthesize_root, SynthOutcome, LOCAL_SYNTH_MAX_BYTES},
};
use crate::store::BoundWorkspace;
use layerfs_content::{inode_leaf::InodeKind, ObjectId};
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

pub(crate) const EXIT_WAIT: Duration = Duration::from_secs(3);
const PRIME_READERS: usize = 2;
const PRIME_QUIET_WINDOW: Duration = Duration::from_millis(150);
const COLD_NFS_MIN_INODES: u64 = 4_096;
const COLD_NFS_MIN_BYTES: u64 = 32 * 1024 * 1024;
const SUBDIR_WAL_SCAN_MAX_INODES: u64 = 4_096;
const MAX_TRACKED_ROOTS: usize = 64;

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

impl PrimerState {
    fn record_failed(&mut self, key: ObjectId) {
        if !self.failed.contains(&key) {
            if self.failed.len() >= MAX_TRACKED_ROOTS {
                self.failed.pop_front();
            }
            self.failed.push_back(key);
        }
    }
}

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

    pub(crate) fn reap_retained(&self) {
        let items = {
            let Ok(mut s) = self.state.lock() else { return };
            if s.retained.is_empty() {
                return;
            }
            std::mem::take(&mut s.retained)
        };
        let kept: Vec<_> = items
            .into_iter()
            .filter(|i| !try_detach_retained(i))
            .collect();
        if !kept.is_empty() {
            if let Ok(mut s) = self.state.lock() {
                s.retained.extend(kept);
            }
        }
    }

    pub(crate) fn wait_idle(&self, limit: Duration) {
        let deadline = Instant::now() + limit;
        if let Ok(mut state) = self.state.lock() {
            state.closing = true;
            state.pending = None;
            self.cv.notify_all();
            while !state.running.is_empty() {
                let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                match self.cv.wait_timeout(state, left) {
                    Ok((guard, _)) => state = guard,
                    Err(_) => break,
                }
            }
        }
        self.reap_retained();
    }

    fn ensure_hook(self: &Arc<Self>) {
        if let Ok(mut slot) = self.hook.lock() {
            if slot.is_none() {
                let weak: Weak<Primer> = Arc::downgrade(self);
                *slot = Some(layerfs_os::process::register_term_cleanup(Box::new(
                    move || {
                        if let Some(p) = weak.upgrade() {
                            p.wait_idle(EXIT_WAIT);
                        }
                    },
                )));
            }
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
        Err(e) => matches!(
            e.raw_os_error(),
            Some(nix::libc::EINVAL | nix::libc::ENOENT)
        ),
    };
    if !unmounted
        || layerfs_os::process::detach_disk(&item.dev_node, false, item.helper_wait).is_err()
    {
        return false;
    }
    let _ = fs::remove_dir(&item.mount_point);
    if !item.image_path.as_os_str().is_empty() {
        let _ = fs::remove_file(&item.image_path);
    }
    true
}

impl ApfsCache {
    pub(crate) fn enable_cold_nfs(&self) {
        self.primer.enabled.store(true, Ordering::Release);
    }

    pub(crate) fn wait_priming(&self) {
        self.primer.wait_idle(EXIT_WAIT);
    }

    pub(crate) fn cold_nfs_route(&self, workspace: &BoundWorkspace) -> ColdNfsRoute {
        if !self.primer.enabled.load(Ordering::Acquire) {
            return ColdNfsRoute::Apfs;
        }
        let Ok(op) = workspace.operation() else {
            return ColdNfsRoute::Apfs;
        };
        let Ok(base) = op.workspace().base() else {
            return ColdNfsRoute::Apfs;
        };
        let (cache_key, root_serial) =
            (content_cache_key(&base), base.root().root_inode().serial());
        if self.is_prime_failed(cache_key) {
            return ColdNfsRoute::IncompatibleNfs { root_serial };
        }
        if self.pool().has_parked(cache_key)
            || self.has_cached_root(cache_key)
            || self.get_primed_lazy(cache_key).is_some()
            || self.has_wal_root(cache_key)
        {
            return ColdNfsRoute::Apfs;
        }
        let base_logical = workspace.base_logical();
        let exceeds = base_logical.is_none_or(|n| n > COLD_NFS_MIN_BYTES)
            || inode_table_count(&base, op.ports()).is_none_or(|n| n > COLD_NFS_MIN_INODES);
        if !exceeds {
            return ColdNfsRoute::Apfs;
        }
        let (kind, has_wal) = classify_flat_root(&base, root_serial, op.ports(), true);
        if !matches!(kind, FlatRootKind::General) || has_wal {
            return ColdNfsRoute::Apfs;
        }
        ColdNfsRoute::ColdNfsPrime {
            cache_key,
            root_serial,
            base_logical,
        }
    }

    pub(crate) fn is_prime_failed(&self, cache_key: ObjectId) -> bool {
        self.primer
            .state
            .lock()
            .is_ok_and(|s| s.failed.contains(&cache_key))
    }

    pub(crate) fn mark_prime_failed(&self, cache_key: ObjectId) {
        if let Ok(mut s) = self.primer.state.lock() {
            s.record_failed(cache_key);
        }
    }

    pub(crate) fn prime_after_commit(&self, workspace: &Arc<BoundWorkspace>, base_logical: u64) {
        if !self.primer.enabled.load(Ordering::Acquire) {
            return;
        }
        let Ok(op) = workspace.operation() else {
            return;
        };
        let Ok(base) = op.workspace().base() else {
            return;
        };
        let cache_key = content_cache_key(&base);
        if self.has_cached_root(cache_key) || self.get_primed_lazy(cache_key).is_some() {
            return;
        }
        self.enqueue_prime(workspace.clone(), cache_key, Some(base_logical), true);
    }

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
            if state.seen.len() >= MAX_TRACKED_ROOTS {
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
            let spawn = !state.worker_alive;
            state.worker_alive = true;
            spawn
        };
        if !should_spawn {
            return;
        }
        Primer::ensure_hook(&self.primer);
        let cache = self.clone();
        if std::thread::Builder::new()
            .name("layerfs-apfs-prime".into())
            .spawn(move || {
                layerfs_os::process::utility_qos_this_thread();
                cache.prime_worker_loop();
            })
            .is_err()
        {
            if let Ok(mut s) = self.primer.state.lock() {
                s.worker_alive = false;
                s.pending = None;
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
                    if let Some(wait) = ready_at.checked_duration_since(Instant::now()) {
                        match self.primer.cv.wait_timeout(state, wait) {
                            Ok((g, _)) => state = g,
                            Err(_) => return,
                        }
                        continue;
                    }
                    let next = state.pending.take().unwrap();
                    if state.running.contains(&next.cache_key)
                        || state.failed.contains(&next.cache_key)
                        || self.has_cached_root(next.cache_key)
                        || self.get_primed_lazy(next.cache_key).is_some()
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
                    Err(PrimeError::Permanent(d)) => {
                        eprintln!("LAYERFS_APFS_PRIME skipped: {d}");
                        true
                    }
                    Err(PrimeError::Transient(d)) => {
                        eprintln!("LAYERFS_APFS_PRIME skipped: {d}");
                        false
                    }
                };
            drop(job.workspace);
            if let Ok(mut state) = self.primer.state.lock() {
                state.running.remove(&job.cache_key);
                if permanent_fail {
                    state.record_failed(job.cache_key);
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
        let operation = workspace
            .control_operation()
            .map_err(|e| PrimeError::Transient(format!("operation: {e:?}")))?;
        let base = operation
            .workspace()
            .base()
            .map_err(|e| PrimeError::Transient(format!("base: {e:?}")))?;
        if content_cache_key(&base) != cache_key {
            return Err(PrimeError::Transient("the Workspace base changed".into()));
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
        let template = self.load_64g_template().map_err(PrimeError::Transient)?;
        let image = match synthesize_root(
            &template,
            &base,
            &aux,
            operation.ports(),
            LOCAL_SYNTH_MAX_BYTES,
        )
        .map_err(PrimeError::Transient)?
        {
            SynthOutcome::Synthesized(img) => img,
            SynthOutcome::NeedsLargerTemplate => {
                return Err(PrimeError::Permanent(
                    "root exceeds 64 GiB synthetic template capacity".into(),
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
            .prime_path("prime-", cache_key)
            .map(|p| p.with_extension("raw"))
            .map_err(|e| PrimeError::Transient(format!("work directory: {e}")))?;
        if let Err(detail) = image.write_local_raw(&path, &aux, operation.ports()) {
            let _ = fs::remove_file(&path);
            return Err(PrimeError::Transient(detail));
        }
        self.promote_clean_image(&path, &Arc::new(image.manifest), cache_key, false);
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
            return Err(PrimeError::Transient("daemon closing".into()));
        }
        self.primer.reap_retained();
        if self
            .primer
            .state
            .lock()
            .is_ok_and(|s| s.retained.iter().any(|i| i.cache_key == cache_key))
        {
            return Err(PrimeError::Transient(
                "previous prime mount is still busy".into(),
            ));
        }
        let tpl = self.ensure_64g_template().map_err(PrimeError::Transient)?;
        let img_path = self
            .prime_path("prime-", cache_key)
            .map(|p| p.with_extension("raw"))
            .map_err(|e| PrimeError::Transient(format!("work directory: {e}")))?;
        let mnt_dir = self
            .prime_path("prime-mnt-", cache_key)
            .map_err(|e| PrimeError::Transient(format!("work directory: {e}")))?;
        let _ = fs::remove_dir(&mnt_dir);
        fs::create_dir_all(&mnt_dir)
            .map_err(|e| PrimeError::Transient(format!("prime mount dir: {e}")))?;
        let (dev_node, vol_dev) = self.attach_local(&tpl, &img_path).map_err(|d| {
            let _ = fs::remove_dir(&mnt_dir);
            PrimeError::Transient(d)
        })?;
        let retain = |mnt_dir, dev_node, img_path| {
            if let Ok(mut s) = self.primer.state.lock() {
                s.retained.push(RetainedPrime {
                    cache_key,
                    mount_point: mnt_dir,
                    dev_node,
                    image_path: img_path,
                    helper_wait: self.helper_wait,
                });
            }
        };
        if let Err(detail) = self.mount_volume(&vol_dev, &mnt_dir, true) {
            if self.eject_device(&dev_node, false).is_ok() {
                let _ = fs::remove_dir(&mnt_dir);
                let _ = fs::remove_file(&img_path);
            } else {
                retain(mnt_dir, dev_node, img_path);
            }
            return Err(PrimeError::Transient(detail));
        }
        let mat_res = materialize_root(base, ports, &mnt_dir);
        let detach = self.detach_image_checked(&mnt_dir, None, &dev_node, false);
        if !matches!(detach, DetachOutcome::Detached) {
            retain(mnt_dir, dev_node, img_path);
            return Err(PrimeError::Transient(format!(
                "prime materialize detach: {detach:?}"
            )));
        }
        let _ = fs::remove_dir(&mnt_dir);
        let manifest = mat_res.map_err(|d| {
            let _ = fs::remove_file(&img_path);
            let msg = format!("materialize fallback: {d}");
            if self.primer.is_closing() {
                PrimeError::Transient(msg)
            } else {
                PrimeError::Permanent(msg)
            }
        })?;
        self.promote_clean_image(&img_path, &Arc::new(manifest), cache_key, false);
        Ok(())
    }
}

pub(super) enum FlatRootKind {
    Empty,
    Tiny16k,
    General,
}

pub(super) fn is_sqlite_or_wal_name(name: &[u8]) -> bool {
    [b"-wal".as_slice(), b"-shm", b".db", b".sqlite", b".sqlite3"]
        .iter()
        .any(|ext| name.ends_with(ext))
}

fn inode_table_count(
    base: &layerfs_vfs::BaseView,
    ports: &crate::store::StorePorts,
) -> Option<u64> {
    use layerfs_content::AuthenticatedObjects;
    let canonical = ports.read_canonical(base.root().inode_table()).ok()?;
    Some(
        layerfs_content::filesystem::tree::inode::decode_inode_page(&canonical)
            .ok()?
            .subtree_count(),
    )
}

fn subdirs_have_wal(
    base: &layerfs_vfs::BaseView,
    start_dirs: &[u64],
    ports: &crate::store::StorePorts,
) -> bool {
    if !inode_table_count(base, ports).is_some_and(|c| c <= SUBDIR_WAL_SCAN_MAX_INODES) {
        return false;
    }
    let mut queue: VecDeque<u64> = start_dirs.iter().copied().collect();
    let mut seen: HashSet<u64> = start_dirs.iter().copied().collect();
    let mut visited = 0u64;
    while let Some(dir_serial) = queue.pop_front() {
        let mut after: Option<Vec<u8>> = None;
        loop {
            let Ok(page) = base.list_after_bytes(dir_serial, after.as_deref(), 512, 65_536) else {
                return false;
            };
            if page.entries.is_empty() {
                break;
            }
            visited = visited.saturating_add(page.entries.len() as u64);
            if visited > SUBDIR_WAL_SCAN_MAX_INODES * 2 {
                return false;
            }
            let serials: Vec<u64> = page.entries.iter().map(|(_, s)| *s).collect();
            for (ec, sc) in page.entries.chunks(256).zip(serials.chunks(256)) {
                let Ok(inodes) = base.values(sc) else {
                    return false;
                };
                for ((name, serial), inode) in ec.iter().zip(inodes) {
                    match inode.map(|i| i.kind) {
                        Some(InodeKind::Directory) if seen.insert(*serial) => {
                            queue.push_back(*serial);
                        }
                        Some(InodeKind::RegularFile)
                            if is_sqlite_or_wal_name(name.as_str().as_bytes()) =>
                        {
                            return true;
                        }
                        _ => {}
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
    serials.chunks(256).any(|chunk| {
        base.values(chunk).is_ok_and(|inodes| {
            inodes
                .into_iter()
                .flatten()
                .any(|i| i.kind == InodeKind::RegularFile)
        })
    })
}

pub(super) fn classify_flat_root(
    base: &layerfs_vfs::BaseView,
    root_serial: u64,
    ports: &crate::store::StorePorts,
    check_wal: bool,
) -> (FlatRootKind, bool) {
    let (limit, byte_limit) = if check_wal { (512, 65_536) } else { (17, 8192) };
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
        let (mut has_wal, mut dir_serials, mut file_roots) = (false, Vec::new(), Vec::new());
        for ((name, serial), entry) in page.entries.iter().zip(inodes) {
            let Some(inode) = entry else {
                return (FlatRootKind::General, has_wal);
            };
            match inode.kind {
                InodeKind::Directory => dir_serials.push(*serial),
                InodeKind::RegularFile => {
                    has_wal |= check_wal && is_sqlite_or_wal_name(name.as_str().as_bytes());
                    file_roots.push(inode.content_root);
                }
                InodeKind::Symlink => {}
            }
        }
        if !dir_serials.is_empty() {
            return (
                FlatRootKind::General,
                has_wal || (check_wal && subdirs_have_wal(base, &dir_serials, ports)),
            );
        }
        if file_roots.is_empty() {
            return (FlatRootKind::Tiny16k, has_wal);
        }
        let total = ports
            .file_lengths(&file_roots)
            .map(|ls| ls.into_iter().fold(0u64, u64::saturating_add));
        let kind = if total.is_ok_and(|n| n <= 1024 * 1024) {
            FlatRootKind::Tiny16k
        } else {
            FlatRootKind::General
        };
        return (kind, has_wal);
    }
    if !check_wal {
        return (FlatRootKind::General, false);
    }
    let mut candidates = Vec::new();
    let mut cur_page = page;
    loop {
        for (name, serial) in &cur_page.entries {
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
        let Some(cursor) = cur_page.continuation else {
            break;
        };
        let Ok(next) =
            base.list_after_bytes(root_serial, Some(cursor.as_str().as_bytes()), 512, 65_536)
        else {
            break;
        };
        if next.entries.is_empty() {
            break;
        }
        cur_page = next;
    }
    let has_wal =
        any_regular_file(base, &candidates) || subdirs_have_wal(base, &[root_serial], ports);
    (FlatRootKind::General, has_wal)
}
