//! In-daemon 16 KiB APFSX multi-volume container pool (for empty/tiny roots)
//! and clean-volume warm-attached cache (for instant same-daemon re-mounts).
use super::{
    ejector::EjectJob,
    image::{run_checked_pub, ApfsCache},
    manifest::Manifest,
};
use layerfs_content::ObjectId;
use std::{
    collections::VecDeque,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, Weak,
    },
    time::{Duration, Instant},
};

const NEWFS_APFS: &str = "/sbin/newfs_apfs";
const MAX_PARKED_VOLUMES: usize = 4;
const MAX_RETIRED_SLICES: usize = 12;
const MAX_CONTAINER_SLICES: u32 = 16;
const MAX_CONTAINER_PHYSICAL_BYTES: u64 = 64 * 1024 * 1024;
static NEXT_CONTAINER_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug)]
pub(crate) struct PooledLease {
    pub(crate) container_id: u64,
    pub(crate) dev_node: String,
    pub(crate) vol_dev: String,
    pub(crate) image_path: PathBuf,
}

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
}

struct PoolInner {
    containers: Mutex<Vec<EmptyContainer>>,
    parked: Mutex<VecDeque<ParkedVolume>>,
    closed: AtomicBool,
    helper_wait: Duration,
    pre_dir: Option<PathBuf>,
}

impl PoolInner {
    fn shutdown(&self, idle_only: bool) {
        self.closed.store(true, Ordering::SeqCst);
        let containers = {
            let mut guard = self.containers.lock().unwrap_or_else(|e| e.into_inner());
            if idle_only {
                let (mut idle, mut i) = (Vec::new(), 0);
                while i < guard.len() {
                    if guard[i].active == 0 {
                        idle.push(guard.swap_remove(i));
                    } else {
                        i += 1;
                    }
                }
                idle
            } else {
                std::mem::take(&mut *guard)
            }
        };
        let parked: Vec<ParkedVolume> = self
            .parked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect();
        for (dev, path) in containers
            .into_iter()
            .map(|c| (c.whole_dev, c.image_path))
            .chain(parked.into_iter().map(|p| (p.dev_node, p.image_path)))
        {
            if eject_one(&dev, idle_only, self.helper_wait) {
                let _ = fs::remove_file(&path);
            }
        }
        if let Some(ref pre_dir) = self.pre_dir {
            for (meta, raw) in [
                ("pre-16k.meta", "pool-1.raw"),
                ("pre-root.meta", "root.raw"),
            ] {
                reclaim_prestaged_entry(pre_dir, meta, raw, idle_only, self.helper_wait);
            }
        }
    }
}

pub(crate) struct ApfsPool {
    inner: Arc<PoolInner>,
    term_hook: Mutex<Option<u64>>,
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
        if slot.is_none() {
            let weak: Weak<PoolInner> = Arc::downgrade(&self.inner);
            *slot = Some(layerfs_os::process::register_term_cleanup(Box::new(
                move || {
                    if let Some(inner) = weak.upgrade() {
                        inner.shutdown(true);
                    }
                },
            )));
        }
    }

    pub(crate) fn shutdown(&self) {
        self.inner.shutdown(false);
    }

    pub(crate) fn take_parked(&self, root_id: ObjectId) -> Option<ParkedVolume> {
        if self.inner.closed.load(Ordering::Acquire) {
            return None;
        }
        let mut parked = self.inner.parked.lock().ok()?;
        let pos = parked.iter().position(|v| v.root_id == root_id)?;
        parked.remove(pos)
    }

    pub(crate) fn has_parked(&self, root_id: ObjectId) -> bool {
        !self.inner.closed.load(Ordering::Acquire)
            && self
                .inner
                .parked
                .lock()
                .is_ok_and(|p| p.iter().any(|v| v.root_id == root_id))
    }

    pub(crate) fn park_clean(&self, vol: ParkedVolume, cache: &ApfsCache) {
        let eject_now = |v: ParkedVolume| {
            let _ = cache.eject_device(&v.dev_node, false);
            cache.unlink_async(v.image_path);
        };
        if self.inner.closed.load(Ordering::Acquire) {
            return eject_now(vol);
        }
        self.ensure_term_hook();
        let evicted = {
            let Ok(mut parked) = self.inner.parked.lock() else {
                return eject_now(vol);
            };
            let mut out = Vec::new();
            if let Some(pos) = parked.iter().position(|v| v.root_id == vol.root_id) {
                out.extend(parked.remove(pos));
            }
            parked.push_back(vol);
            while parked.len() > MAX_PARKED_VOLUMES {
                out.extend(parked.pop_front());
            }
            out
        };
        for old in evicted {
            cache.eject_async(EjectJob {
                dev_node: old.dev_node,
                force: false,
                image_path: old.image_path,
                lazy_server: None,
            });
        }
    }

    pub(crate) fn acquire_empty(&self, cache: &ApfsCache) -> Result<PooledLease, String> {
        if self.inner.closed.load(Ordering::Acquire) {
            return Err("apfs pool closed".to_owned());
        }
        self.ensure_term_hook();

        enum Action {
            Ready(PooledLease),
            CreateSlice(u64, String, String, PathBuf, u32),
            NewContainer,
        }

        let action = {
            let mut containers = self
                .inner
                .containers
                .lock()
                .map_err(|_| "apfs pool poisoned".to_owned())?;
            let mut chosen = Action::NewContainer;
            for c in containers.iter_mut().filter(|c| !c.retiring) {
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
                    chosen = Action::CreateSlice(
                        c.id,
                        c.whole_dev.clone(),
                        c.container_dev.clone(),
                        c.image_path.clone(),
                        slice,
                    );
                    break;
                }
            }
            chosen
        };

        match action {
            Action::Ready(lease) => return Ok(lease),
            Action::CreateSlice(id, whole_dev, container_dev, image_path, slice) => {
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

        let id = NEXT_CONTAINER_ID.fetch_add(1, Ordering::Relaxed);
        let pool_img = cache.pool_image_path(id);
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
        });
        Ok(lease)
    }

    pub(crate) fn release_empty(&self, lease: PooledLease, clean_empty: bool, cache: &ApfsCache) {
        let mut to_eject = None;
        if let Ok(mut containers) = self.inner.containers.lock() {
            if let Some(pos) = containers.iter().position(|c| c.id == lease.container_id) {
                let c = &mut containers[pos];
                c.active = c.active.saturating_sub(1);
                let closed = self.inner.closed.load(Ordering::Acquire);
                if clean_empty && !c.retiring && !closed {
                    c.ready_vols.push(lease.vol_dev);
                } else {
                    c.retired_slices += 1;
                    let phys = fs::metadata(&c.image_path)
                        .map(|m| m.blocks().saturating_mul(512))
                        .unwrap_or(0);
                    if c.retired_slices >= MAX_RETIRED_SLICES
                        || phys > MAX_CONTAINER_PHYSICAL_BYTES
                        || (c.ready_vols.is_empty() && c.next_slice > MAX_CONTAINER_SLICES)
                    {
                        c.retiring = true;
                    }
                }
                if c.retiring && c.active == 0 {
                    let removed = containers.remove(pos);
                    to_eject = Some((removed.whole_dev, removed.image_path));
                }
            }
        }
        if let Some((dev_node, image_path)) = to_eject {
            cache.eject_async(EjectJob {
                dev_node,
                force: false,
                image_path,
                lazy_server: None,
            });
        }
    }
}

impl Drop for ApfsPool {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.term_hook.lock() {
            if let Some(id) = slot.take() {
                layerfs_os::process::unregister_term_cleanup(id);
            }
        }
        self.inner.shutdown(false);
    }
}

fn container_dev_from_vol(vol_dev: &str) -> Option<String> {
    let (disk, slice) = vol_dev.strip_prefix("/dev/disk")?.split_once('s')?;
    let is_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    (is_digits(disk) && is_digits(slice)).then(|| format!("/dev/disk{disk}"))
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

fn eject_one(dev_node: &str, idle_only: bool, wait: Duration) -> bool {
    if !idle_only {
        let _ = layerfs_os::process::detach_disk(dev_node, false, wait);
        return true;
    }
    match layerfs_os::process::eject_disk(dev_node) {
        Ok(()) => true,
        Err(err) => matches!(
            err.raw_os_error(),
            Some(nix::libc::ENOENT | nix::libc::ENXIO)
        ),
    }
}

pub(super) fn reclaim_prestaged_entry(
    pre_dir: &Path,
    meta_name: &str,
    raw_name: &str,
    idle_only: bool,
    wait: Duration,
) {
    let seq = NEXT_CONTAINER_ID.fetch_add(1, Ordering::Relaxed);
    let claimed = pre_dir.join(format!("reclaim-{}-{seq}-{meta_name}", std::process::id()));
    if fs::rename(pre_dir.join(meta_name), &claimed).is_err() {
        return;
    }
    let whole = fs::read_to_string(&claimed)
        .ok()
        .and_then(|s| s.split_whitespace().next().map(str::to_owned));
    let _ = fs::remove_file(&claimed);
    if let Some(dev) = whole {
        if eject_one(&dev, idle_only, wait) {
            let _ = fs::remove_file(pre_dir.join(raw_name));
        }
    }
}
