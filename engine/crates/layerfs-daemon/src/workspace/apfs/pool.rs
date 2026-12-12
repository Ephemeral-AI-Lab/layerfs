//! In-daemon 16 KiB APFSX multi-volume container pool (for empty/tiny roots)
//! and clean-volume warm-attached cache (for instant same-daemon re-mounts).
//!
//! Every attached backing disk image owned by this module is ejected on both
//! normal daemon drop (`ApfsPool::drop`) and `SIGTERM` (via
//! `layerfs_os::process::register_term_cleanup`) through the confirmed
//! `layerfs_os::process::eject_disk`; a device still backing a mounted volume
//! is never forced off and stays for launcher teardown.

use super::{
    image::{run_checked_pub, ApfsCache},
    manifest::Manifest,
};
use layerfs_content::ObjectId;
use std::{
    collections::VecDeque,
    fmt, fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex, Weak,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

const NEWFS_APFS: &str = "/sbin/newfs_apfs";
const MAX_PARKED_VOLUMES: usize = 4;
const MAX_RETIRED_SLICES: usize = 12;
const MAX_CONTAINER_SLICES: u32 = 16;
const MAX_CONTAINER_PHYSICAL_BYTES: u64 = 64 * 1024 * 1024;

static NEXT_CONTAINER_ID: AtomicU64 = AtomicU64::new(1);

/// One isolated APFSX volume leased from a daemon-owned 16 KiB ASIF container.
#[derive(Clone, Debug)]
pub(crate) struct PooledLease {
    pub(crate) container_id: u64,
    pub(crate) dev_node: String,
    pub(crate) vol_dev: String,
    pub(crate) image_path: PathBuf,
}

/// One cleanly unmounted local APFSX volume kept attached in the daemon for
/// near-instant re-mount of the same immutable `root_id`.
pub(crate) struct ParkedVolume {
    pub(crate) root_id: ObjectId,
    pub(crate) dev_node: String,
    pub(crate) vol_dev: String,
    pub(crate) image_path: PathBuf,
    pub(crate) manifest: Arc<Manifest>,
}

struct EmptyContainer {
    id: u64,
    whole_dev: String,
    container_dev: String,
    image_path: PathBuf,
    ready_vols: Vec<String>,
    next_slice: u32,
    active: usize,
    retired_slices: usize,
    retiring: bool,
    precreating: bool,
}

struct PoolInner {
    containers: Mutex<Vec<EmptyContainer>>,
    parked: Mutex<VecDeque<ParkedVolume>>,
    closed: AtomicBool,
    helper_wait: Duration,
    pre_dir: Option<PathBuf>,
}

impl PoolInner {
    fn shutdown_all(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let containers: Vec<EmptyContainer> = {
            let mut guard = self.containers.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        let parked: Vec<ParkedVolume> = {
            let mut guard = self.parked.lock().unwrap_or_else(|e| e.into_inner());
            guard.drain(..).collect()
        };
        for c in containers {
            eject_best_effort(&c.whole_dev, self.helper_wait);
            let _ = fs::remove_file(&c.image_path);
        }
        for p in parked {
            eject_best_effort(&p.dev_node, self.helper_wait);
            let _ = fs::remove_file(&p.image_path);
        }
        if let Some(ref pre_dir) = self.pre_dir {
            reclaim_unclaimed_prestaged(pre_dir, false, self.helper_wait);
        }
    }

    /// Fast `SIGTERM` cleanup: ejects only idle resources (unmounted parked
    /// volumes and pooled containers with `active == 0`) via the confirmed
    /// `DKIOCEJECT` (`layerfs_os::process::eject_disk`). Containers still backing mounted Workspaces stay untouched
    /// for launcher teardown, matching live non-pooled Workspaces and avoiding
    /// slow forced detaches during signal exit.
    fn shutdown_idle(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let idle_containers: Vec<EmptyContainer> = {
            let mut guard = self.containers.lock().unwrap_or_else(|e| e.into_inner());
            let mut idle = Vec::new();
            let mut i = 0;
            while i < guard.len() {
                if guard[i].active == 0 {
                    idle.push(guard.swap_remove(i));
                } else {
                    i += 1;
                }
            }
            idle
        };
        let parked: Vec<ParkedVolume> = {
            let mut guard = self.parked.lock().unwrap_or_else(|e| e.into_inner());
            guard.drain(..).collect()
        };
        for c in idle_containers {
            if eject_idle_only(&c.whole_dev) {
                let _ = fs::remove_file(&c.image_path);
            }
        }
        for p in parked {
            if eject_idle_only(&p.dev_node) {
                let _ = fs::remove_file(&p.image_path);
            }
        }
        if let Some(ref pre_dir) = self.pre_dir {
            reclaim_unclaimed_prestaged(pre_dir, true, self.helper_wait);
        }
    }
}

pub(crate) struct ApfsPool {
    inner: Arc<PoolInner>,
    term_hook: Mutex<Option<u64>>,
}

impl std::fmt::Debug for ApfsPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ApfsPool")
    }
}

impl ApfsPool {
    pub(crate) fn new(helper_wait: Duration, pre_dir: Option<PathBuf>) -> Self {
        let pool = Self {
            inner: Arc::new(PoolInner {
                containers: Mutex::new(Vec::new()),
                parked: Mutex::new(VecDeque::new()),
                closed: AtomicBool::new(false),
                helper_wait,
                pre_dir,
            }),
            term_hook: Mutex::new(None),
        };
        if pool.inner.pre_dir.as_ref().is_some_and(|d| d.is_dir()) {
            pool.ensure_term_hook();
        }
        pool
    }

    pub(crate) fn pre_dir(&self) -> Option<&Path> {
        self.inner.pre_dir.as_deref()
    }

    fn ensure_term_hook(&self) {
        let mut slot = self.term_hook.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_some() {
            return;
        }
        let weak: Weak<PoolInner> = Arc::downgrade(&self.inner);
        let id = layerfs_os::process::register_term_cleanup(Box::new(move || {
            if let Some(inner) = weak.upgrade() {
                inner.shutdown_idle();
            }
        }));
        *slot = Some(id);
    }

    /// Immediately ejects every pooled container and parked clean volume.
    pub(crate) fn shutdown(&self) {
        self.inner.shutdown_all();
    }

    /// Pops a cleanly parked already-attached volume matching `root_id`, if any.
    pub(crate) fn take_parked(&self, root_id: ObjectId) -> Option<ParkedVolume> {
        if self.inner.closed.load(Ordering::Acquire) {
            return None;
        }
        let mut parked = self.inner.parked.lock().ok()?;
        let pos = parked.iter().position(|v| v.root_id == root_id)?;
        parked.remove(pos)
    }

    /// Whether a cleanly parked volume of `root_id` waits for reuse; takes nothing.
    pub(crate) fn has_parked(&self, root_id: ObjectId) -> bool {
        !self.inner.closed.load(Ordering::Acquire)
            && self
                .inner
                .parked
                .lock()
                .is_ok_and(|parked| parked.iter().any(|v| v.root_id == root_id))
    }

    /// Parks a cleanly unmounted local volume for instant reuse by the next
    /// mount of `root_id` in this daemon (bounded to `MAX_PARKED_VOLUMES`).
    pub(crate) fn park_clean(&self, vol: ParkedVolume, cache: &ApfsCache) {
        if self.inner.closed.load(Ordering::Acquire) {
            let _ = cache.eject_device(&vol.dev_node, false);
            cache.unlink_async(vol.image_path);
            return;
        }
        self.ensure_term_hook();
        let evicted = {
            let Ok(mut parked) = self.inner.parked.lock() else {
                let _ = cache.eject_device(&vol.dev_node, false);
                cache.unlink_async(vol.image_path);
                return;
            };
            let mut out = Vec::new();
            // Keep at most one parked volume per root_id.
            if let Some(pos) = parked.iter().position(|v| v.root_id == vol.root_id) {
                if let Some(old) = parked.remove(pos) {
                    out.push(old);
                }
            }
            parked.push_back(vol);
            while parked.len() > MAX_PARKED_VOLUMES {
                if let Some(old) = parked.pop_front() {
                    out.push(old);
                }
            }
            out
        };
        for old in evicted {
            let _ = cache.eject_device(&old.dev_node, false);
            cache.unlink_async(old.image_path);
        }
    }

    /// Leases an empty Case-Sensitive 16 KiB APFSX volume from an already-attached
    /// daemon pool container, creating/attaching a fresh 16 KiB ASIF container on
    /// first use (or when existing containers are retiring/full).
    pub(crate) fn acquire_empty(&self, cache: &ApfsCache) -> Result<PooledLease, String> {
        if self.inner.closed.load(Ordering::Acquire) {
            return Err("apfs pool closed".to_owned());
        }
        self.ensure_term_hook();

        // 1. Fast path: pop an already-formatted ready slice or allocate a new
        //    slice on an existing non-retiring container.
        enum Action {
            Ready(PooledLease),
            CreateSlice {
                id: u64,
                whole_dev: String,
                container_dev: String,
                image_path: PathBuf,
                slice: u32,
            },
            NewContainer,
        }

        let action = {
            let mut containers = self
                .inner
                .containers
                .lock()
                .map_err(|_| "apfs pool poisoned".to_owned())?;
            let mut chosen = Action::NewContainer;
            for c in containers.iter_mut() {
                if c.retiring {
                    continue;
                }
                if let Some(vol_dev) = c.ready_vols.pop() {
                    c.active += 1;
                    chosen = Action::Ready(PooledLease {
                        container_id: c.id,
                        dev_node: c.whole_dev.clone(),
                        vol_dev,
                        image_path: c.image_path.clone(),
                    });
                    break;
                }
                if c.next_slice <= MAX_CONTAINER_SLICES {
                    let slice = c.next_slice;
                    c.next_slice += 1;
                    c.active += 1;
                    chosen = Action::CreateSlice {
                        id: c.id,
                        whole_dev: c.whole_dev.clone(),
                        container_dev: c.container_dev.clone(),
                        image_path: c.image_path.clone(),
                        slice,
                    };
                    break;
                }
            }
            chosen
        };

        match action {
            Action::Ready(lease) => return Ok(lease),
            Action::CreateSlice {
                id,
                whole_dev,
                container_dev,
                image_path,
                slice,
            } => {
                match add_apfs_slice(&container_dev, slice, self.inner.helper_wait) {
                    Ok(vol_dev) => {
                        return Ok(PooledLease {
                            container_id: id,
                            dev_node: whole_dev,
                            vol_dev,
                            image_path,
                        });
                    }
                    Err(_) => {
                        // Mark container retiring and fall through to attach a fresh one.
                        if let Ok(mut containers) = self.inner.containers.lock() {
                            if let Some(c) = containers.iter_mut().find(|c| c.id == id) {
                                c.active = c.active.saturating_sub(1);
                                c.retiring = true;
                            }
                        }
                    }
                }
            }
            Action::NewContainer => {}
        }

        // 2. Attach a new 16 KiB sparse raw container cloned from template-16k.raw
        //    (slice 1 only). Later mounts use `Action::CreateSlice` synchronously on
        //    the mount path when no pre-provisioned slice is ready, while `release_empty`
        //    triggers background slice pre-provisioning after retired slices once idle.
        let id = NEXT_CONTAINER_ID.fetch_add(1, Ordering::Relaxed);
        let pool_img = cache.pool_image_path(id, "raw");
        let (whole_dev, vol_dev) = match cache.take_prestaged_16k(&pool_img) {
            Some(pair) => pair,
            None => {
                let tpl_img = cache.ensure_16k_raw_template()?;
                cache.attach_local(&tpl_img, &pool_img)?
            }
        };
        let Some(container_dev) = container_dev_from_vol(&vol_dev) else {
            let _ = cache.eject_device(&whole_dev, false);
            let _ = fs::remove_file(&pool_img);
            return Err(format!("unexpected APFS volume device {vol_dev}"));
        };
        let lease = PooledLease {
            container_id: id,
            dev_node: whole_dev.clone(),
            vol_dev,
            image_path: pool_img.clone(),
        };
        {
            let mut containers = self
                .inner
                .containers
                .lock()
                .map_err(|_| "apfs pool poisoned".to_owned())?;
            if self.inner.closed.load(Ordering::Acquire) {
                drop(containers);
                let _ = cache.eject_device(&whole_dev, false);
                let _ = fs::remove_file(&pool_img);
                return Err("apfs pool closed".to_owned());
            }
            containers.push(EmptyContainer {
                id,
                whole_dev,
                container_dev,
                image_path: pool_img,
                ready_vols: Vec::new(),
                next_slice: 2,
                active: 1,
                retired_slices: 0,
                retiring: false,
                precreating: false,
            });
        }
        Ok(lease)
    }

    /// Releases a previously leased pooled volume after `unmount(2)` succeeded.
    /// If `clean_empty` is true, returns the volume to `ready_vols` immediately;
    /// otherwise retires the slice and rotates the container once idle & heavy.
    pub(crate) fn release_empty(&self, lease: PooledLease, clean_empty: bool, cache: &ApfsCache) {
        let mut to_eject: Option<(String, PathBuf)> = None;
        let mut want_precreate = false;
        if let Ok(mut containers) = self.inner.containers.lock() {
            if let Some(pos) = containers.iter().position(|c| c.id == lease.container_id) {
                let c = &mut containers[pos];
                c.active = c.active.saturating_sub(1);
                let closed = self.inner.closed.load(Ordering::Acquire);
                if clean_empty && !c.retiring && !closed {
                    c.ready_vols.push(lease.vol_dev);
                } else {
                    c.retired_slices += 1;
                    let phys_bytes = fs::metadata(&c.image_path)
                        .map(|m| m.blocks().saturating_mul(512))
                        .unwrap_or(0);
                    if c.retired_slices >= MAX_RETIRED_SLICES
                        || phys_bytes > MAX_CONTAINER_PHYSICAL_BYTES
                        || (c.ready_vols.is_empty() && c.next_slice > MAX_CONTAINER_SLICES)
                    {
                        c.retiring = true;
                    }
                    if !c.retiring
                        && !closed
                        && c.active == 0
                        && c.ready_vols.is_empty()
                        && !c.precreating
                        && c.next_slice <= MAX_CONTAINER_SLICES
                    {
                        c.precreating = true;
                        want_precreate = true;
                    }
                }
                if c.retiring && c.active == 0 && !c.precreating {
                    let removed = containers.remove(pos);
                    to_eject = Some((removed.whole_dev, removed.image_path));
                }
            }
        }
        if want_precreate {
            self.spawn_precreate(lease.container_id);
        }
        if let Some((whole, img)) = to_eject {
            let cache_bg = cache.clone();
            let _ = std::thread::Builder::new()
                .name("layerfs-apfs-retire".into())
                .spawn(move || {
                    let _ = cache_bg.eject_device(&whole, false);
                    cache_bg.unlink_async(img);
                });
        }
    }

    fn spawn_precreate(&self, container_id: u64) {
        let weak = Arc::downgrade(&self.inner);
        let _ = std::thread::Builder::new()
            .name("layerfs-apfs-precreate".into())
            .spawn(move || {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                if inner.closed.load(Ordering::Acquire) {
                    return;
                }
                let plan = {
                    let Ok(mut containers) = inner.containers.lock() else {
                        return;
                    };
                    let Some(c) = containers.iter_mut().find(|c| c.id == container_id) else {
                        return;
                    };
                    if c.retiring || c.next_slice > MAX_CONTAINER_SLICES {
                        c.precreating = false;
                        return;
                    }
                    let slice = c.next_slice;
                    c.next_slice += 1;
                    (c.container_dev.clone(), slice)
                };
                let created = add_apfs_slice(&plan.0, plan.1, inner.helper_wait);
                let mut to_eject = None;
                if let Ok(mut containers) = inner.containers.lock() {
                    if let Some(pos) = containers.iter().position(|c| c.id == container_id) {
                        let c = &mut containers[pos];
                        c.precreating = false;
                        if inner.closed.load(Ordering::Acquire) {
                            let removed = containers.remove(pos);
                            to_eject = Some((removed.whole_dev, removed.image_path));
                        } else {
                            match created {
                                Ok(vol) if !c.retiring => c.ready_vols.push(vol),
                                _ => {
                                    if c.retiring && c.active == 0 {
                                        let removed = containers.remove(pos);
                                        to_eject = Some((removed.whole_dev, removed.image_path));
                                    }
                                }
                            }
                        }
                    }
                }
                if let Some((whole, img)) = to_eject {
                    eject_best_effort(&whole, inner.helper_wait);
                    let _ = fs::remove_file(&img);
                }
            });
    }
}

impl Drop for ApfsPool {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.term_hook.lock() {
            if let Some(id) = slot.take() {
                layerfs_os::process::unregister_term_cleanup(id);
            }
        }
        self.inner.shutdown_all();
    }
}

fn container_dev_from_vol(vol_dev: &str) -> Option<String> {
    let rest = vol_dev.strip_prefix("/dev/disk")?;
    let (disk_num, slice_num) = rest.split_once('s')?;
    if disk_num.is_empty()
        || !disk_num.bytes().all(|b| b.is_ascii_digit())
        || slice_num.is_empty()
        || !slice_num.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some(format!("/dev/disk{disk_num}"))
}

fn add_apfs_slice(container_dev: &str, slice: u32, wait: Duration) -> Result<String, String> {
    let label = format!("LayerFS-{slice}");
    run_checked_pub(NEWFS_APFS, &["-A", "-e", "-v", &label, container_dev], wait)?;
    let vol_dev = format!("{container_dev}s{slice}");
    let deadline = Instant::now() + Duration::from_secs(2);
    while !Path::new(&vol_dev).exists() {
        if Instant::now() >= deadline {
            return Err(format!("timed out waiting for APFS volume {vol_dev}"));
        }
        std::thread::sleep(Duration::from_micros(300));
    }
    Ok(vol_dev)
}

/// Ejects a pool device on normal teardown; one still mounted stays attached.
fn eject_best_effort(dev_node: &str, wait: Duration) {
    let _ = layerfs_os::process::detach_disk(dev_node, false, wait);
}

/// Non-forcing fast eject for unmounted idle pool/parked devices during
/// `SIGTERM`. Returns true when the disk is detached (or already gone).
fn eject_idle_only(dev_node: &str) -> bool {
    match layerfs_os::process::eject_disk(dev_node) {
        Ok(()) => true,
        Err(err)
            if matches!(
                err.raw_os_error(),
                Some(nix::libc::ENOENT) | Some(nix::libc::ENXIO)
            ) =>
        {
            true
        }
        Err(_) => false,
    }
}

fn reclaim_unclaimed_prestaged(pre_dir: &Path, idle_only: bool, wait: Duration) {
    let pid = std::process::id();
    for (meta_name, raw_name) in [
        ("pre-16k.meta", "pool-1.raw"),
        ("pre-tiny16k.meta", "ws-0.raw"),
        ("pre-root.meta", "root.raw"),
    ] {
        let src_meta = pre_dir.join(meta_name);
        let claimed = pre_dir.join(format!("reclaim-{pid}-{meta_name}"));
        if fs::rename(&src_meta, &claimed).is_err() {
            continue;
        }
        let whole = fs::read_to_string(&claimed)
            .ok()
            .and_then(|s| s.split_whitespace().next().map(str::to_owned));
        let _ = fs::remove_file(&claimed);
        if let Some(dev) = whole {
            let ejected = if idle_only {
                eject_idle_only(&dev)
            } else {
                eject_best_effort(&dev, wait);
                true
            };
            if ejected {
                let _ = fs::remove_file(pre_dir.join(raw_name));
            }
        }
    }
}

struct ReaperInner {
    tx: Option<mpsc::Sender<PathBuf>>,
    handle: Option<JoinHandle<()>>,
}

pub(crate) struct FileReaper {
    inner: Mutex<ReaperInner>,
}

impl FileReaper {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(ReaperInner {
                tx: None,
                handle: None,
            }),
        }
    }

    pub(crate) fn unlink(&self, path: PathBuf) {
        let Ok(mut guard) = self.inner.lock() else {
            let _ = fs::remove_file(&path);
            return;
        };
        if guard.tx.is_none() {
            let (tx, rx) = mpsc::channel::<PathBuf>();
            match std::thread::Builder::new()
                .name("layerfs-apfs-reaper".into())
                .spawn(move || {
                    while let Ok(p) = rx.recv() {
                        let _ = fs::remove_file(&p);
                    }
                }) {
                Ok(handle) => {
                    guard.tx = Some(tx);
                    guard.handle = Some(handle);
                }
                Err(_) => {
                    drop(guard);
                    let _ = fs::remove_file(&path);
                    return;
                }
            }
        }
        if let Some(tx) = &guard.tx {
            if tx.send(path.clone()).is_err() {
                drop(guard);
                let _ = fs::remove_file(&path);
            }
        }
    }
}

impl Drop for FileReaper {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.tx.take();
            if let Some(handle) = guard.handle.take() {
                let _ = handle.join();
            }
        }
    }
}

impl fmt::Debug for FileReaper {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FileReaper")
    }
}
