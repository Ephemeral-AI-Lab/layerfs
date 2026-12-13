//! Case-Sensitive APFS (`APFSX`, DiskImages2) base image cache and in-process
//! attach / `union -> update` mount / unmount / eject lifecycle for macOS.
use super::{
    ejector::{DiskEjector, EjectJob},
    manifest::Manifest,
    oracle::LazyDirOracleSpec,
    pool::{ApfsPool, FileReaper},
    prime::Primer,
    synth_blank::write_blank_apfsx_template,
    synth_template::{ApfsTemplate, LazyImageBacking},
};
use layerfs_content::ObjectId;
use nix::fcntl::{Flock, FlockArg};
use nix::libc;
use std::{
    collections::VecDeque,
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime},
};

const NEWFS_APFS: &str = "/sbin/newfs_apfs";
const MOUNT_APFS: &str = "/sbin/mount_apfs";
const HDIUTIL: &str = "/usr/bin/hdiutil";
const ROUTE_ENV: &str = "LAYERFS_MACOS_ROUTE";
/// Sparse virtual capacity of 64 GiB lazy APFSX images (~4 MiB physical when empty).
const VIRTUAL_BYTES: u64 = 64 * 1024 * 1024 * 1024;
/// Sparse virtual capacity of local 16 GiB single-CIB APFSX templates (`~14 ms` probe).
const LOCAL_VIRTUAL_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const MAX_CACHED_ROOTS: usize = 16;
const MAX_WAL_ROOTS: usize = 256;

static NEXT_TMP: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
pub(crate) enum DetachOutcome {
    Detached,
    Busy(String),
    Failed(String),
}

struct CmdOut {
    success: bool,
    text: String,
}

type CachedTemplate = Arc<Mutex<Option<(PathBuf, Arc<ApfsTemplate>)>>>;
type MemManifestEntry = (ObjectId, SystemTime, Arc<Manifest>);

#[derive(Clone)]
pub(crate) struct PrimedLazy {
    pub(crate) backing: Arc<LazyImageBacking>,
    pub(crate) manifest: Arc<Manifest>,
    pub(crate) lazy_oracle: Option<Arc<LazyDirOracleSpec>>,
}

#[derive(Clone)]
pub(crate) struct ApfsCache {
    cache_root: PathBuf,
    work_root: PathBuf,
    helper_wait: Duration,
    reaper: Arc<FileReaper>,
    ejector: Arc<DiskEjector>,
    template_16g_parsed: CachedTemplate,
    template_64g_parsed: CachedTemplate,
    manifests_mem: Arc<Mutex<VecDeque<MemManifestEntry>>>,
    primed_lazy: Arc<Mutex<Option<(ObjectId, PrimedLazy)>>>,
    wal_roots_mem: Arc<Mutex<VecDeque<ObjectId>>>,
    pool: Arc<ApfsPool>,
    pub(super) primer: Arc<Primer>,
}

impl fmt::Debug for ApfsCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApfsCache")
            .field("cache_root", &self.cache_root)
            .field("work_root", &self.work_root)
            .finish()
    }
}

impl ApfsCache {
    pub(crate) fn new(cache_root: PathBuf, work_root: PathBuf, helper_wait: Duration) -> Self {
        let pre_dir = work_root
            .parent()
            .and_then(Path::parent)
            .filter(|p| p.file_name().is_some_and(|n| n == "daemon"))
            .and_then(Path::parent)
            .map(|sb| sb.join("apfs-pre"));
        Self {
            cache_root,
            work_root,
            helper_wait,
            reaper: Arc::new(FileReaper::new()),
            ejector: Arc::new(DiskEjector::new(helper_wait)),
            template_16g_parsed: Arc::new(Mutex::new(None)),
            template_64g_parsed: Arc::new(Mutex::new(None)),
            manifests_mem: Arc::new(Mutex::new(VecDeque::with_capacity(MAX_CACHED_ROOTS))),
            primed_lazy: Arc::new(Mutex::new(None)),
            wal_roots_mem: Arc::new(Mutex::new(VecDeque::with_capacity(MAX_WAL_ROOTS))),
            pool: Arc::new(ApfsPool::new(helper_wait, pre_dir)),
            primer: Arc::new(Primer::default()),
        }
    }

    pub(crate) fn pool(&self) -> &ApfsPool {
        &self.pool
    }

    pub(crate) fn pool_image_path(&self, id: u64, ext: &str) -> PathBuf {
        self.work_root.join(format!("pool-{id}.{ext}"))
    }

    /// Queues an already-detached per-Workspace sparse raw image for deletion
    /// off the unmount reply path; joined cleanly on `ApfsCache::drop`.
    pub(crate) fn unlink_async(&self, path: PathBuf) {
        self.reaper.unlink(path);
    }

    /// Queues an already-unmounted backing device for confirmed asynchronous
    /// `detach_disk`, `LazyHttpServer::stop()`, and backing-file deletion.
    pub(crate) fn eject_async(&self, job: EjectJob) {
        self.ejector.enqueue(job);
    }

    /// Waits for all queued asynchronous ejects to finish cleanly.
    pub(crate) fn drain_ejects(&self) {
        self.ejector.drain();
    }

    /// True when the macOS APFSX toolchain is present and not disabled via
    /// `LAYERFS_MACOS_ROUTE=nfs`.
    pub(crate) fn available() -> bool {
        if std::env::var(ROUTE_ENV).is_ok_and(|v| v.eq_ignore_ascii_case("nfs")) {
            return false;
        }
        Path::new(NEWFS_APFS).is_file()
            && Path::new(MOUNT_APFS).is_file()
            && Path::new(HDIUTIL).is_file()
    }

    /// A background priming image of `root_id` in this daemon's own work
    /// directory (its parent made here), which `reclaim_work` clears.
    pub(super) fn prime_image_path(&self, root_id: ObjectId) -> io::Result<PathBuf> {
        fs::create_dir_all(&self.work_root)?;
        Ok(self
            .work_root
            .join(format!("prime-{}.raw", hex_id(root_id))))
    }

    pub(crate) fn workspace_image_path(&self, namespace: i64, ext: &str) -> PathBuf {
        self.work_root.join(format!("ws-{namespace}.{ext}"))
    }

    /// Reclaims stale per-daemon workspace images left by a previous crashed
    /// daemon of this exact directory, ejecting any attached disk devices
    /// before removing backing files.
    pub(crate) fn reclaim_work(&self) -> Vec<String> {
        let _ = fs::remove_file(self.cache_root.join("template-16k.asif"));
        if !self.work_root.exists() {
            return Vec::new();
        }
        eject_images_under(&self.work_root, self.helper_wait);
        match fs::remove_dir_all(&self.work_root) {
            Ok(()) => vec![format!(
                "removed apfs leftovers under {}",
                self.work_root.display()
            )],
            Err(_) => Vec::new(),
        }
    }

    fn roots_dir(&self) -> PathBuf {
        self.cache_root.join("roots")
    }

    fn locks_dir(&self) -> PathBuf {
        self.cache_root.join("locks")
    }

    fn root_paths(&self, root_id: ObjectId) -> (PathBuf, PathBuf) {
        let hex = hex_id(root_id);
        let dir = self.roots_dir();
        let asif = dir.join(format!("{hex}.asif"));
        let man = dir.join(format!("{hex}.manifest"));
        if asif.is_file() {
            (asif, man)
        } else {
            (dir.join(format!("{hex}.raw")), man)
        }
    }

    fn root_paths_with_ext(&self, root_id: ObjectId, ext: &str) -> (PathBuf, PathBuf) {
        let hex = hex_id(root_id);
        let dir = self.roots_dir();
        (
            dir.join(format!("{hex}.{ext}")),
            dir.join(format!("{hex}.manifest")),
        )
    }

    /// Fast lock-free check whether `root_id` already has a cached base image.
    pub(crate) fn has_cached_root(&self, root_id: ObjectId) -> bool {
        let (img, man) = self.root_paths(root_id);
        img.is_file() && man.is_file()
    }

    pub(crate) fn has_primed_lazy(&self, root_id: ObjectId) -> bool {
        self.primed_lazy
            .lock()
            .ok()
            .is_some_and(|g| g.as_ref().is_some_and(|(id, _)| *id == root_id))
    }

    pub(crate) fn get_primed_lazy(&self, root_id: ObjectId) -> Option<PrimedLazy> {
        self.primed_lazy.lock().ok().and_then(|g| {
            g.as_ref()
                .filter(|(id, _)| *id == root_id)
                .map(|(_, p)| p.clone())
        })
    }

    pub(crate) fn remember_primed_lazy(&self, root_id: ObjectId, entry: PrimedLazy) {
        if let Ok(mut g) = self.primed_lazy.lock() {
            *g = Some((root_id, entry));
        }
    }

    fn wal_roots_dir(&self) -> PathBuf {
        self.cache_root.join("wal-roots")
    }

    fn wal_root_path(&self, root_id: ObjectId) -> PathBuf {
        self.wal_roots_dir().join(hex_id(root_id))
    }

    fn remember_wal_root_locked(mem: &mut VecDeque<ObjectId>, root_id: ObjectId) {
        mem.retain(|&id| id != root_id);
        while mem.len() >= MAX_WAL_ROOTS {
            mem.pop_front();
        }
        mem.push_back(root_id);
    }

    fn evict_wal_roots_lru_locked(dir: &Path, mem: &mut VecDeque<ObjectId>, keep: ObjectId) {
        let Ok(rd) = fs::read_dir(dir) else {
            return;
        };
        let mut items: Vec<(SystemTime, bool, usize, ObjectId, PathBuf)> = Vec::new();
        for entry in rd.flatten() {
            let path = entry.path();
            let Some(id) = path
                .file_name()
                .and_then(|s| s.to_str())
                .and_then(|s| s.parse::<ObjectId>().ok())
            else {
                continue;
            };
            let mtime = fs::metadata(&path)
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            let mem_pos = mem.iter().position(|&kept| kept == id).unwrap_or(0);
            items.push((mtime, id == keep, mem_pos, id, path));
        }
        if items.len() <= MAX_WAL_ROOTS {
            return;
        }
        items.sort_by_key(|&(mtime, is_keep, mem_pos, _, _)| (mtime, is_keep, mem_pos));
        let drop_n = items.len() - MAX_WAL_ROOTS;
        for (_, _, _, id, path) in items.into_iter().take(drop_n) {
            let _ = fs::remove_file(path);
            mem.retain(|&kept| kept != id);
        }
    }

    pub(crate) fn has_wal_root(&self, root_id: ObjectId) -> bool {
        let path = self.wal_root_path(root_id);
        if !path.is_file() {
            if let Ok(mut g) = self.wal_roots_mem.lock() {
                g.retain(|&id| id != root_id);
            }
            return false;
        }
        touch_lru(&path);
        if let Ok(mut g) = self.wal_roots_mem.lock() {
            Self::remember_wal_root_locked(&mut g, root_id);
        }
        true
    }

    pub(crate) fn mark_wal_root(&self, root_id: ObjectId) {
        let dir = self.wal_roots_dir();
        let path = self.wal_root_path(root_id);
        let Ok(mut mem) = self.wal_roots_mem.lock() else {
            return;
        };
        if fs::create_dir_all(&dir).is_ok()
            && OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .open(&path)
                .is_ok()
        {
            touch_lru(&path);
            Self::evict_wal_roots_lru_locked(&dir, &mut mem, root_id);
        }
        Self::remember_wal_root_locked(&mut mem, root_id);
    }

    /// Returns `(image_path, manifest_path)` if `root_id` is already cached.
    pub(crate) fn cached_base_paths(&self, root_id: ObjectId) -> Option<(PathBuf, PathBuf)> {
        let (img, man) = self.root_paths(root_id);
        if img.is_file() && man.is_file() {
            touch_lru(&man);
            Some((img, man))
        } else {
            None
        }
    }

    /// Loads `man_path` from the in-memory `Arc<Manifest>` cache when `mtime`
    /// matches, else parses it from disk once and caches it.
    pub(crate) fn load_cached_manifest(
        &self,
        root_id: ObjectId,
        man_path: &Path,
    ) -> io::Result<Arc<Manifest>> {
        let mtime = fs::metadata(man_path)
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        if let Ok(mut guard) = self.manifests_mem.lock() {
            if let Some(pos) = guard
                .iter()
                .position(|(id, ts, _)| *id == root_id && *ts == mtime)
            {
                let item = guard.remove(pos).unwrap();
                let out = item.2.clone();
                guard.push_back(item);
                return Ok(out);
            }
        }
        let arc_man = Arc::new(Manifest::read_file(man_path)?);
        self.remember_manifest(root_id, man_path, arc_man.clone());
        Ok(arc_man)
    }

    fn remember_manifest(&self, root_id: ObjectId, man_path: &Path, manifest: Arc<Manifest>) {
        let mtime = fs::metadata(man_path)
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        if let Ok(mut guard) = self.manifests_mem.lock() {
            guard.retain(|(id, _, _)| *id != root_id);
            if guard.len() >= MAX_CACHED_ROOTS {
                guard.pop_front();
            }
            guard.push_back((root_id, mtime, manifest));
        }
    }

    /// Claims the unified pre-staged 16 KiB image from `<sandbox>/apfs-pre/`
    /// for either an `Empty` pool container or a `Tiny16k` Workspace mount.
    pub(crate) fn take_prestaged_16k(&self, dst_pool_img: &Path) -> Option<(String, String)> {
        self.take_prestaged_ready("pre-16k.meta", "pool-1.raw", dst_pool_img)
    }

    /// Claims the unified pre-staged 16 KiB image for `Tiny16k` mounts
    /// (falling back to any legacy `pre-tiny16k.meta` if present).
    pub(crate) fn take_prestaged_tiny16k(&self, dst_ws_img: &Path) -> Option<(String, String)> {
        self.take_prestaged_ready("pre-16k.meta", "pool-1.raw", dst_ws_img)
            .or_else(|| self.take_prestaged_ready("pre-tiny16k.meta", "ws-0.raw", dst_ws_img))
    }

    /// Claims the cached root image the Sandbox pre-staged (`root.raw`,
    /// `pre-root.meta`: whole disk, volume, root hex) when it is `root_id`'s;
    /// another root's stays for the daemon's end to eject.
    pub(crate) fn take_prestaged_root(
        &self,
        root_id: ObjectId,
        dst_ws_img: &Path,
    ) -> Option<(String, String)> {
        let pre_dir = self.pool.pre_dir()?;
        let text = fs::read_to_string(pre_dir.join("pre-root.meta")).ok()?;
        (text.split_whitespace().nth(2)? == hex_id(root_id))
            .then(|| self.take_prestaged_ready("pre-root.meta", "root.raw", dst_ws_img))?
    }

    fn take_prestaged_ready(
        &self,
        meta_name: &str,
        raw_name: &str,
        dst_img: &Path,
    ) -> Option<(String, String)> {
        let pre_dir = self.pool.pre_dir()?;
        let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let claimed = pre_dir.join(format!("claim-{}-{seq}.meta", std::process::id()));
        fs::rename(pre_dir.join(meta_name), &claimed).ok()?;
        let text = fs::read_to_string(&claimed).ok();
        let _ = fs::remove_file(&claimed);
        let text = text?;
        let mut parts = text.split_whitespace();
        let whole = parts.next()?.to_owned();
        let vol = parts.next()?.to_owned();
        if let Some(parent) = dst_img.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if fs::rename(pre_dir.join(raw_name), dst_img).is_err() {
            let _ = self.eject_device(&whole, false);
            return None;
        }
        Some((whole, vol))
    }

    fn ensure_dirs(&self) -> io::Result<()> {
        fs::create_dir_all(&self.cache_root)?;
        fs::create_dir_all(self.roots_dir())?;
        fs::create_dir_all(self.locks_dir())?;
        let marker = self.cache_root.join(".metadata_never_index");
        if !marker.exists() {
            let _ = File::create(&marker);
        }
        Ok(())
    }

    /// Ensures a formatted 4 KiB Case-Sensitive APFS sparse raw template of
    /// `virtual_bytes` capacity (`template-16g.raw` or `template.raw`) exists.
    pub(crate) fn ensure_template(&self) -> Result<PathBuf, String> {
        self.ensure_4k_template("template-16g.raw", "template-16g.lock", LOCAL_VIRTUAL_BYTES)
    }

    pub(crate) fn ensure_64g_template(&self) -> Result<PathBuf, String> {
        self.ensure_4k_template("template.raw", "template.lock", VIRTUAL_BYTES)
    }

    fn ensure_4k_template(
        &self,
        file_name: &str,
        lock_name: &str,
        virtual_bytes: u64,
    ) -> Result<PathBuf, String> {
        self.ensure_dirs()
            .map_err(|e| format!("apfs cache dirs: {e}"))?;
        let template = self.cache_root.join(file_name);
        if template.is_file() {
            return Ok(template);
        }
        let _lock = lock_file(&self.locks_dir().join(lock_name))
            .map_err(|e| format!("lock template: {e}"))?;
        if template.is_file() {
            return Ok(template);
        }
        // Synthesize the blank 4 KiB APFSX container purely in Rust (~0.3 ms,
        // zero DiskImages2 attach / newfs_apfs / eject) into a sibling temp
        // file and rename atomically into `cache_root`.
        let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let tmp_img = self
            .cache_root
            .join(format!("{file_name}-{pid}-{seq}.tmp.raw"));
        let _ = fs::remove_file(&tmp_img);

        let build = (|| -> Result<(), String> {
            write_blank_apfsx_template(&tmp_img, 4096, virtual_bytes)?;
            fs::rename(&tmp_img, &template).map_err(|e| format!("rename template: {e}"))?;
            Ok(())
        })();

        if build.is_err() {
            let _ = fs::remove_file(&tmp_img);
        }
        build?;
        Ok(template)
    }

    /// Loads and caches the parsed sparse blocks of 16 GiB `template-16g.raw`.
    pub(crate) fn load_template(&self) -> Result<(PathBuf, Arc<ApfsTemplate>), String> {
        Self::load_cached_tpl(&self.template_16g_parsed, || self.ensure_template())
    }

    /// Loads and caches the parsed sparse blocks of 64 GiB `template.raw` (large lazy fallback).
    pub(crate) fn load_64g_template(&self) -> Result<(PathBuf, Arc<ApfsTemplate>), String> {
        Self::load_cached_tpl(&self.template_64g_parsed, || self.ensure_64g_template())
    }

    fn load_cached_tpl(
        slot: &CachedTemplate,
        ensure: impl FnOnce() -> Result<PathBuf, String>,
    ) -> Result<(PathBuf, Arc<ApfsTemplate>), String> {
        if let Ok(guard) = slot.lock() {
            if let Some((path, tpl)) = guard.as_ref() {
                if path.is_file() {
                    return Ok((path.clone(), tpl.clone()));
                }
            }
        }
        let path = ensure()?;
        let tpl = Arc::new(ApfsTemplate::load(&path)?);
        if let Ok(mut guard) = slot.lock() {
            *guard = Some((path.clone(), tpl.clone()));
        }
        Ok((path, tpl))
    }

    /// Ensures the blank formatted Case-Sensitive 16 KiB Apple-Silicon-aligned
    /// APFS sparse raw template (`template-16k.raw`) exists once per machine
    /// cache, combining 16 KiB sequential write speed (~2x native APFS) with
    /// fast sparse-raw `cp -R` metadata speed and ~130 ms `DiskImages2` attach.
    pub(crate) fn ensure_16k_raw_template(&self) -> Result<PathBuf, String> {
        self.ensure_dirs()
            .map_err(|e| format!("apfs cache dirs: {e}"))?;
        let template = self.cache_root.join("template-16k.raw");
        let _ = fs::remove_file(self.cache_root.join("template-16k.asif"));
        if template.is_file() {
            return Ok(template);
        }
        let _lock = lock_file(&self.locks_dir().join("template-16k-raw.lock"))
            .map_err(|e| format!("lock 16k raw template: {e}"))?;
        if template.is_file() {
            return Ok(template);
        }
        let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let tmp_img = self
            .cache_root
            .join(format!("template-16k-{pid}-{seq}.tmp.raw"));
        let _ = fs::remove_file(&tmp_img);

        let build = (|| -> Result<(), String> {
            write_blank_apfsx_template(&tmp_img, 16_384, LOCAL_VIRTUAL_BYTES)?;
            fs::rename(&tmp_img, &template).map_err(|e| format!("rename 16k raw template: {e}"))?;
            Ok(())
        })();

        if build.is_err() {
            let _ = fs::remove_file(&tmp_img);
            return self.ensure_template();
        }
        Ok(template)
    }

    /// CoW-clones `src_img` to `ws_img` via `clonefile(2)` and attaches it
    /// in-process via `DiskImages2` (`autoMount = NO`).
    pub(crate) fn attach_local(
        &self,
        src_img: &Path,
        ws_img: &Path,
    ) -> Result<(String, String), String> {
        if let Some(parent) = ws_img.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir apfs work: {e}"))?;
        }
        let _ = fs::remove_file(ws_img);
        layerfs_os::process::clonefile(src_img, ws_img)
            .map_err(|e| format!("clonefile workspace image: {e}"))?;
        self.attach_existing(ws_img)
    }

    /// Attaches an already-prepared local `.raw` or `.asif` image in-process via
    /// `DiskImages2`. Cleans up `ws_img` on attach failure.
    pub(crate) fn attach_existing(&self, ws_img: &Path) -> Result<(String, String), String> {
        self.drain_ejects();
        match layerfs_os::process::di2_attach(path_str(ws_img)?, None, true) {
            Ok((whole, Some(vol))) => Ok((whole, vol)),
            Ok((whole, None)) => {
                let _ = self.eject_device(&whole, false);
                let _ = fs::remove_file(ws_img);
                Err(format!("no APFS volume found for {whole}"))
            }
            Err(err) => {
                let _ = fs::remove_file(ws_img);
                Err(format!("di2 attach {}: {err}", ws_img.display()))
            }
        }
    }

    /// Attaches a virtual loopback HTTP/1.1 raw image with a local `DiskImages2`
    /// CoW `.shadow` file for zero-materialization cold mounts.
    pub(crate) fn attach_lazy_http(
        &self,
        url: &str,
        ws_shadow: &Path,
    ) -> Result<(String, String), String> {
        if let Some(parent) = ws_shadow.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir apfs work: {e}"))?;
        }
        let _ = fs::remove_file(ws_shadow);
        self.drain_ejects();
        match layerfs_os::process::di2_attach(url, Some(ws_shadow), true) {
            Ok((whole, Some(vol))) => Ok((whole, vol)),
            Ok((whole, None)) => {
                let _ = self.eject_device(&whole, false);
                let _ = fs::remove_file(ws_shadow);
                Err(format!("no APFS volume found for {whole}"))
            }
            Err(err) => {
                let _ = fs::remove_file(ws_shadow);
                Err(format!("di2 lazy attach {url}: {err}"))
            }
        }
    }

    /// Mounts an already-attached APFS volume device at `mount_point` directly
    /// in-process via `mount(2)` (`~3.5–7 ms`, zero `/sbin/mount_apfs` subprocess).
    /// When `mount_point` is empty, mounts with `MNT_UNION` so macOS `fseventsd`
    /// skips the volume (zero `.fseventsd` pollution). When `clear_union` is
    /// true (freshly attached volumes), immediately issues an in-process
    /// `MNT_UPDATE` `mount(2)` to clear `MNT_UNION` and restore 1.00x non-union
    /// APFS metadata speed; reused/parked volumes keep `MNT_UNION` so fast
    /// remounts never race `fseventsd`.
    pub(crate) fn mount_volume(
        &self,
        vol_dev: &str,
        mount_point: &Path,
        clear_union: bool,
    ) -> Result<(), String> {
        let empty_dir = fs::read_dir(mount_point).is_ok_and(|mut rd| rd.next().is_none());
        layerfs_os::process::mount_apfs_volume(vol_dev, mount_point, empty_dir, clear_union)
            .map_err(|e| format!("mount_apfs {vol_dev} -> {}: {e}", mount_point.display()))
    }

    /// Unmounts `mount_point` via `unmount(2)` without ejecting the backing
    /// virtual disk device (used for pooled container slices and clean parked
    /// volumes).
    pub(crate) fn unmount_only(&self, mount_point: &Path, force: bool) -> DetachOutcome {
        match layerfs_os::process::unmount_path(mount_point, force) {
            Ok(()) => DetachOutcome::Detached,
            Err(err) => match err.raw_os_error() {
                Some(libc::EINVAL) | Some(libc::ENOENT) => DetachOutcome::Detached,
                Some(libc::EBUSY) => {
                    DetachOutcome::Busy(format!("unmount({}): {err}", mount_point.display()))
                }
                _ if !force => {
                    DetachOutcome::Failed(format!("unmount({}): {err}", mount_point.display()))
                }
                _ => DetachOutcome::Detached,
            },
        }
    }

    /// Unmounts `mount_point` via `unmount(2)` and ejects `dev_node` through
    /// [`Self::eject_device`], which waits for `diskarbitrationd` to see the
    /// unmount before `DKIOCEJECT`.
    /// A busy normal `unmount(2)` leaves the mount and disk untouched.
    pub(crate) fn detach_image(
        &self,
        mount_point: &Path,
        dev_node: &str,
        force: bool,
    ) -> DetachOutcome {
        match self.unmount_only(mount_point, force) {
            DetachOutcome::Detached => {}
            other => return other,
        }
        match self.eject_device(dev_node, force) {
            Ok(()) => DetachOutcome::Detached,
            Err(detail) => {
                let lower = detail.to_ascii_lowercase();
                if lower.contains("busy") || lower.contains("in use") || lower.contains("resource")
                {
                    DetachOutcome::Busy(detail)
                } else {
                    DetachOutcome::Failed(detail)
                }
            }
        }
    }

    /// Ejects an unmounted virtual disk device through
    /// [`layerfs_os::process::detach_disk`]: `DKIOCEJECT` once nothing of it
    /// is mounted and `diskarbitrationd` saw the unmount, else `hdiutil
    /// detach` while nothing of it is mounted. `force` (`-force`) is only for
    /// an explicit forced teardown; a mounted volume is never ejected.
    pub(crate) fn eject_device(&self, dev_node: &str, force: bool) -> Result<(), String> {
        layerfs_os::process::detach_disk(dev_node, force, self.helper_wait)
            .map_err(|err| format!("eject {dev_node}: {err}"))
    }

    /// Promotes an unmounted clean Workspace image into `apfs-cache/roots/` via
    /// `clonefile(2)`, keeping `ws_img` intact so the caller can also park it in
    /// the daemon's warm volume cache.
    pub(crate) fn promote_clean_image_cloned(
        &self,
        ws_img: &Path,
        manifest: &Arc<Manifest>,
        root_id: ObjectId,
    ) {
        self.promote_inner(ws_img, manifest, root_id, true);
    }

    pub(crate) fn promote_clean_image(
        &self,
        ws_img: &Path,
        manifest: &Arc<Manifest>,
        root_id: ObjectId,
    ) {
        self.promote_inner(ws_img, manifest, root_id, false);
    }

    fn promote_inner(
        &self,
        ws_img: &Path,
        manifest: &Arc<Manifest>,
        root_id: ObjectId,
        keep_source: bool,
    ) {
        let cleanup_src = || {
            if !keep_source {
                let _ = fs::remove_file(ws_img);
            }
        };
        let ext = match ws_img.extension().and_then(|e| e.to_str()) {
            Some("asif") => "asif",
            Some("raw") => "raw",
            _ => return cleanup_src(),
        };
        if self.ensure_dirs().is_err() || self.has_cached_root(root_id) {
            return cleanup_src();
        }
        let hex = hex_id(root_id);
        let Ok(_lock) = lock_file(&self.locks_dir().join(format!("{hex}.lock"))) else {
            return cleanup_src();
        };
        if self.has_cached_root(root_id) {
            return cleanup_src();
        }
        let (img_path, man_path) = self.root_paths_with_ext(root_id, ext);
        let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let tmp_man = self
            .roots_dir()
            .join(format!("{hex}-{pid}-{seq}.promote.manifest"));
        let placed_img = if keep_source {
            let tmp_img = self
                .roots_dir()
                .join(format!("{hex}-{pid}-{seq}.tmp.{ext}"));
            let _ = fs::remove_file(&tmp_img);
            let ok = layerfs_os::process::clonefile(ws_img, &tmp_img).is_ok()
                && manifest.write_file(&tmp_man).is_ok()
                && fs::rename(&tmp_img, &img_path).is_ok();
            if !ok {
                let _ = fs::remove_file(&tmp_img);
            }
            ok
        } else {
            manifest.write_file(&tmp_man).is_ok() && fs::rename(ws_img, &img_path).is_ok()
        };
        if placed_img && fs::rename(&tmp_man, &man_path).is_ok() {
            self.remember_manifest(root_id, &man_path, manifest.clone());
            self.evict_lru();
        } else {
            let _ = fs::remove_file(&tmp_man);
            cleanup_src();
        }
    }

    fn evict_lru(&self) {
        let Ok(rd) = fs::read_dir(self.roots_dir()) else {
            return;
        };
        let mut items: Vec<(SystemTime, PathBuf, PathBuf)> = Vec::new();
        for entry in rd.flatten() {
            let path = entry.path();
            let ext = path.extension().and_then(|e| e.to_str());
            if !matches!(ext, Some("raw") | Some("asif")) {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if stem.contains(".tmp") {
                continue;
            }
            let man = self.roots_dir().join(format!("{stem}.manifest"));
            let mtime = fs::metadata(&man)
                .or_else(|_| fs::metadata(&path))
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            items.push((mtime, path, man));
        }
        if items.len() <= MAX_CACHED_ROOTS {
            return;
        }
        items.sort_by_key(|(mtime, _, _)| *mtime);
        let drop_n = items.len() - MAX_CACHED_ROOTS;
        for (_, img, man) in items.into_iter().take(drop_n) {
            let _ = fs::remove_file(img);
            let _ = fs::remove_file(man);
        }
    }
}

/// Detaches any disk image still attached in `hdiutil info` whose backing path
/// lies under `dir`, before deleting `dir`.
fn eject_images_under(dir: &Path, limit: Duration) {
    let Ok(CmdOut {
        success: true,
        text,
        ..
    }) = run_bounded(HDIUTIL, &["info"], limit)
    else {
        return;
    };
    let mut prefixes = vec![dir.to_path_buf()];
    if let Ok(real) = dir.canonicalize() {
        if real != dir {
            prefixes.push(real);
        }
    }
    for block in text.split("================================================") {
        let mut matched = false;
        let mut whole: Option<String> = None;
        let mut mounts: Vec<PathBuf> = Vec::new();
        for line in block.lines() {
            if let Some(rest) = line
                .strip_prefix("image-path")
                .or_else(|| line.strip_prefix("shadow-path"))
            {
                if let Some((_, val)) = rest.split_once(':') {
                    let p = Path::new(val.trim());
                    if prefixes.iter().any(|pre| p.starts_with(pre)) {
                        matched = true;
                    }
                }
            }
            let trimmed = line.trim();
            if trimmed.starts_with("/dev/disk") {
                let mut parts = trimmed.split('\t');
                if let Some(dev) = parts.next().map(str::trim) {
                    if whole.is_none() {
                        whole = Some(dev.to_owned());
                    }
                }
                if let Some(mp) = parts.nth(1).map(str::trim).filter(|s| !s.is_empty()) {
                    mounts.push(PathBuf::from(mp));
                }
            }
        }
        if matched {
            for mp in mounts {
                let _ = layerfs_os::process::unmount_path(&mp, true);
            }
            // An earlier daemon's leftovers, its mounts just forced off:
            // forced teardown, still never past a volume left mounted.
            if let Some(dev) = whole {
                let _ = layerfs_os::process::detach_disk(&dev, true, limit);
            }
        }
    }
}

fn lock_file(path: &Path) -> io::Result<Flock<File>> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    Flock::lock(file, FlockArg::LockExclusive).map_err(|(_, errno)| io::Error::from(errno))
}

fn touch_lru(path: &Path) {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    let _ = layerfs_os::process::set_mtime_nofollow(path, now.as_secs() as i64, now.subsec_nanos());
}

fn path_str(path: &Path) -> Result<&str, String> {
    path.to_str()
        .ok_or_else(|| format!("non-utf8 path {}", path.display()))
}

/// Content-addressed APFSX cache key derived solely from `(inode_table, root_serial)`
/// so identical committed trees share cached APFSX images and parked volumes even
/// across distinct Stores with independent `InodeScope`s.
pub(crate) fn content_cache_key(base: &layerfs_vfs::BaseView) -> ObjectId {
    let mut stream = ObjectId::stream();
    stream.update(b"layerfs-apfs-content-v1\0");
    stream.update(&base.root().inode_table().to_bytes());
    stream.update(&base.root().root_inode().serial().to_le_bytes());
    stream.finish()
}

fn hex_id(id: ObjectId) -> String {
    let mut s = String::with_capacity(64);
    for byte in id.to_bytes() {
        use std::fmt::Write;
        let _ = write!(&mut s, "{byte:02x}");
    }
    s
}

pub(crate) fn run_checked_pub(bin: &str, args: &[&str], limit: Duration) -> Result<String, String> {
    run_checked(bin, args, limit)
}

fn run_checked(bin: &str, args: &[&str], limit: Duration) -> Result<String, String> {
    let out = run_bounded(bin, args, limit)?;
    if out.success {
        Ok(out.text)
    } else {
        Err(format!("{bin} {}: {}", args.join(" "), out.text.trim()))
    }
}

fn run_bounded(bin: &str, args: &[&str], limit: Duration) -> Result<CmdOut, String> {
    let mut child = Command::new(bin)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn {bin}: {e}"))?;
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let deadline = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{bin} timed out after {}s", limit.as_secs()));
            }
            Err(e) => return Err(format!("wait {bin}: {e}")),
        }
    };
    let mut out = String::new();
    let mut err = String::new();
    if let Some(mut s) = stdout.take() {
        let _ = s.read_to_string(&mut out);
    }
    if let Some(mut s) = stderr.take() {
        let _ = s.read_to_string(&mut err);
    }
    let text = if status.success() || err.trim().is_empty() {
        out
    } else {
        err
    };
    Ok(CmdOut {
        success: status.success(),
        text,
    })
}
