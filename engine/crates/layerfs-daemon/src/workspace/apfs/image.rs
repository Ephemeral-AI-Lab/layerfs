//! Case-Sensitive APFS (`APFSX`, DiskImages2) base image cache and in-process
//! attach / `union -> update` mount / unmount / eject lifecycle for macOS.
use super::{
    ejector::{DiskEjector, EjectJob},
    manifest::Manifest,
    oracle::LazyDirOracleSpec,
    pool::{reclaim_prestaged_entry, ApfsPool},
    prime::Primer,
    synth_blank::write_blank_apfsx_template,
    synth_template::{ApfsTemplate, LazyImageBacking},
    wal_roots::WalRoots,
};
use layerfs_content::ObjectId;
use nix::{
    fcntl::{Flock, FlockArg},
    libc,
};
use std::{
    collections::VecDeque,
    fmt,
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, SystemTime},
};

const HDIUTIL: &str = "/usr/bin/hdiutil";
const VIRTUAL_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const MAX_CACHED_ROOTS: usize = 16;
static NEXT_TMP: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
pub(crate) enum DetachOutcome {
    Detached,
    Busy(String),
    Failed(String),
}

type MemManifestEntry = (ObjectId, SystemTime, Arc<Manifest>);

#[derive(Clone)]
pub(crate) struct PrimedLazy {
    pub(crate) backing: Arc<LazyImageBacking>,
    pub(crate) manifest: Arc<Manifest>,
    pub(crate) lazy_oracle: Option<Arc<LazyDirOracleSpec>>,
}

#[derive(Clone)]
pub(crate) struct ApfsCache {
    pub(super) cache_root: PathBuf,
    work_root: PathBuf,
    pub(super) helper_wait: Duration,
    ejector: Arc<DiskEjector>,
    manifests_mem: Arc<Mutex<VecDeque<MemManifestEntry>>>,
    primed_lazy: Arc<Mutex<Option<(ObjectId, PrimedLazy)>>>,
    pub(super) wal_roots: Arc<Mutex<WalRoots>>,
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
            ejector: Arc::new(DiskEjector::new(helper_wait)),
            manifests_mem: Arc::new(Mutex::new(VecDeque::with_capacity(MAX_CACHED_ROOTS))),
            primed_lazy: Arc::new(Mutex::new(None)),
            wal_roots: Arc::new(Mutex::new(WalRoots::new())),
            pool: Arc::new(ApfsPool::new(helper_wait, pre_dir)),
            primer: Arc::new(Primer::default()),
        }
    }

    pub(crate) fn pool(&self) -> &ApfsPool {
        &self.pool
    }

    pub(crate) fn pool_image_path(&self, id: u64) -> PathBuf {
        self.work_root.join(format!("pool-{id}.raw"))
    }

    pub(crate) fn workspace_image_path(&self, namespace: i64, ext: &str) -> PathBuf {
        self.work_root.join(format!("ws-{namespace}.{ext}"))
    }

    pub(crate) fn unlink_async(&self, image_path: PathBuf) {
        self.ejector.enqueue(EjectJob {
            dev_node: String::new(),
            force: false,
            image_path,
            lazy_server: None,
        });
    }

    pub(crate) fn eject_async(&self, job: EjectJob) {
        self.ejector.enqueue(job);
    }

    pub(crate) fn drain_ejects(&self) {
        self.ejector.drain();
        self.primer.reap_retained();
    }

    pub(crate) fn route(
    ) -> Result<layerfs_os::macos_route::MacosRouteDecision, layerfs_os::macos_route::MacosRouteError>
    {
        layerfs_os::macos_route::macos_route_from_env()
    }

    pub(super) fn prime_path(&self, prefix: &str, root_id: ObjectId) -> io::Result<PathBuf> {
        fs::create_dir_all(&self.work_root)?;
        Ok(self.work_root.join(format!("{prefix}{}", hex_id(root_id))))
    }

    pub(crate) fn reclaim_work(&self) -> Vec<String> {
        if !self.work_root.exists() {
            return Vec::new();
        }
        eject_images_under(&self.work_root, self.helper_wait);
        fs::remove_dir_all(&self.work_root)
            .map(|()| {
                vec![format!(
                    "removed apfs leftovers under {}",
                    self.work_root.display()
                )]
            })
            .unwrap_or_default()
    }

    fn roots_dir(&self) -> PathBuf {
        self.cache_root.join("roots")
    }

    fn locks_dir(&self) -> PathBuf {
        self.cache_root.join("locks")
    }

    fn root_paths(&self, root_id: ObjectId) -> (PathBuf, PathBuf) {
        let (hex, dir) = (hex_id(root_id), self.roots_dir());
        (
            dir.join(format!("{hex}.raw")),
            dir.join(format!("{hex}.manifest")),
        )
    }

    pub(crate) fn has_cached_root(&self, root_id: ObjectId) -> bool {
        let (img, man) = self.root_paths(root_id);
        img.is_file() && man.is_file()
    }

    pub(crate) fn get_primed_lazy(&self, root_id: ObjectId) -> Option<PrimedLazy> {
        self.primed_lazy
            .lock()
            .ok()?
            .as_ref()
            .filter(|(id, _)| *id == root_id)
            .map(|(_, p)| p.clone())
    }

    pub(crate) fn remember_primed_lazy(&self, root_id: ObjectId, entry: PrimedLazy) {
        if let Ok(mut g) = self.primed_lazy.lock() {
            *g = Some((root_id, entry));
        }
    }

    pub(crate) fn cached_base_paths(&self, root_id: ObjectId) -> Option<(PathBuf, PathBuf)> {
        let (img, man) = self.root_paths(root_id);
        (img.is_file() && man.is_file()).then(|| {
            touch_lru(&man);
            (img, man)
        })
    }

    pub(crate) fn load_cached_manifest(
        &self,
        root_id: ObjectId,
        man_path: &Path,
    ) -> io::Result<Arc<Manifest>> {
        let mtime = file_mtime(man_path);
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
        let mtime = file_mtime(man_path);
        if let Ok(mut guard) = self.manifests_mem.lock() {
            guard.retain(|(id, _, _)| *id != root_id);
            if guard.len() >= MAX_CACHED_ROOTS {
                guard.pop_front();
            }
            guard.push_back((root_id, mtime, manifest));
        }
    }

    pub(crate) fn take_prestaged_16k(&self, dst_img: &Path) -> Option<(String, String)> {
        self.take_prestaged_ready("pre-16k.meta", "pool-1.raw", dst_img, VIRTUAL_BYTES)
    }

    pub(crate) fn take_prestaged_root(
        &self,
        root_id: ObjectId,
        dst_img: &Path,
    ) -> Option<(String, String)> {
        let text = fs::read_to_string(self.pool.pre_dir()?.join("pre-root.meta")).ok()?;
        (text.split_whitespace().nth(2)? == hex_id(root_id))
            .then(|| self.take_prestaged_ready("pre-root.meta", "root.raw", dst_img, 0))?
    }

    pub(crate) fn has_prestaged_root(&self) -> bool {
        self.pool
            .pre_dir()
            .is_some_and(|d| d.join("pre-root.meta").exists())
    }

    pub(crate) fn discard_prestaged_root(&self) {
        if let Some(pre_dir) = self.pool.pre_dir() {
            reclaim_prestaged_entry(
                pre_dir,
                "pre-root.meta",
                "root.raw",
                false,
                self.helper_wait,
            );
        }
    }

    fn take_prestaged_ready(
        &self,
        meta_name: &str,
        raw_name: &str,
        dst_img: &Path,
        min_bytes: u64,
    ) -> Option<(String, String)> {
        let pre_dir = self.pool.pre_dir()?;
        let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let claimed = pre_dir.join(format!("claim-{}-{seq}.meta", std::process::id()));
        fs::rename(pre_dir.join(meta_name), &claimed).ok()?;
        let text = fs::read_to_string(&claimed).ok();
        let _ = fs::remove_file(&claimed);
        let text = text?;
        let mut parts = text.split_whitespace();
        let (whole, vol) = (parts.next()?.to_owned(), parts.next()?.to_owned());
        let src_raw = pre_dir.join(raw_name);
        if min_bytes > 0 && !fs::metadata(&src_raw).is_ok_and(|m| m.len() >= min_bytes) {
            let _ = self.eject_device(&whole, false);
            let _ = fs::remove_file(&src_raw);
            return None;
        }
        if let Some(parent) = dst_img.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if fs::rename(&src_raw, dst_img).is_err() {
            let _ = self.eject_device(&whole, false);
            return None;
        }
        Some((whole, vol))
    }

    fn ensure_dirs(&self) -> io::Result<()> {
        fs::create_dir_all(self.roots_dir())?;
        fs::create_dir_all(self.locks_dir())?;
        let marker = self.cache_root.join(".metadata_never_index");
        if !marker.exists() {
            let _ = File::create(&marker);
        }
        Ok(())
    }

    fn ensure_template(
        &self,
        file_name: &str,
        lock_name: &str,
        block_size: usize,
        min_bytes: u64,
    ) -> Result<PathBuf, String> {
        self.ensure_dirs()
            .map_err(|e| format!("apfs cache dirs: {e}"))?;
        let template = self.cache_root.join(file_name);
        let valid = |p: &Path| {
            fs::metadata(p).is_ok_and(|m| m.is_file() && (min_bytes == 0 || m.len() >= min_bytes))
        };
        if valid(&template) {
            return Ok(template);
        }
        let _lock = lock_file(&self.locks_dir().join(lock_name))
            .map_err(|e| format!("lock {file_name}: {e}"))?;
        if valid(&template) {
            return Ok(template);
        }
        let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let tmp = self
            .cache_root
            .join(format!("{file_name}-{}-{seq}.tmp.raw", std::process::id()));
        let _ = fs::remove_file(&tmp);
        let build = write_blank_apfsx_template(&tmp, block_size, VIRTUAL_BYTES).and_then(|()| {
            fs::rename(&tmp, &template).map_err(|e| format!("rename template: {e}"))
        });
        if build.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        build?;
        Ok(template)
    }

    pub(crate) fn ensure_64g_template(&self) -> Result<PathBuf, String> {
        self.ensure_template("template.raw", "template.lock", 4096, 0)
    }

    pub(crate) fn load_64g_template(&self) -> Result<ApfsTemplate, String> {
        let path = self.ensure_64g_template()?;
        let len = fs::metadata(&path)
            .map_err(|e| format!("stat template: {e}"))?
            .len();
        ApfsTemplate::from_capacity(len)
    }

    pub(crate) fn ensure_16k_raw_template(&self) -> Result<PathBuf, String> {
        self.ensure_template(
            "template-16k.raw",
            "template-16k-raw.lock",
            16_384,
            VIRTUAL_BYTES,
        )
        .or_else(|_| self.ensure_64g_template())
    }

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

    pub(crate) fn attach_existing(&self, ws_img: &Path) -> Result<(String, String), String> {
        let src = ws_img
            .to_str()
            .ok_or_else(|| format!("non-utf8 path {}", ws_img.display()))?;
        self.attach_di2(src, None, ws_img)
    }

    pub(crate) fn attach_lazy_http(
        &self,
        url: &str,
        ws_shadow: &Path,
    ) -> Result<(String, String), String> {
        if let Some(parent) = ws_shadow.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir apfs work: {e}"))?;
        }
        let _ = fs::remove_file(ws_shadow);
        self.attach_di2(url, Some(ws_shadow), ws_shadow)
    }

    fn attach_di2(
        &self,
        source: &str,
        shadow: Option<&Path>,
        cleanup: &Path,
    ) -> Result<(String, String), String> {
        self.drain_ejects();
        match layerfs_os::process::di2_attach(source, shadow, true) {
            Ok((whole, Some(vol))) => Ok((whole, vol)),
            Ok((whole, None)) => {
                let _ = self.eject_device(&whole, false);
                let _ = fs::remove_file(cleanup);
                Err(format!("no APFS volume found for {whole}"))
            }
            Err(err) => {
                let _ = fs::remove_file(cleanup);
                Err(format!("di2 attach {source}: {err}"))
            }
        }
    }

    pub(crate) fn mount_volume(
        &self,
        vol_dev: &str,
        mount_point: &Path,
        clear_union: bool,
    ) -> Result<bool, String> {
        let empty_dir = fs::read_dir(mount_point).is_ok_and(|mut rd| rd.next().is_none());
        layerfs_os::process::mount_apfs_volume(vol_dev, mount_point, empty_dir, clear_union)
            .map_err(|e| format!("mount_apfs {vol_dev} -> {}: {e}", mount_point.display()))?;
        Ok(empty_dir)
    }

    pub(crate) fn unmount_only_checked(
        &self,
        mount_point: &Path,
        expected_vol_dev: Option<&str>,
        force: bool,
    ) -> DetachOutcome {
        let do_unmount = || {
            layerfs_os::process::unmount_checked(mount_point, force, |entry| {
                entry.fstype == "apfs" && expected_vol_dev.is_none_or(|vol| entry.from == vol)
            })
        };
        #[cfg(feature = "daemon-fault")]
        let res = if force
            && crate::workspace::fault::fires(
                crate::workspace::fault::FaultPoint::ApfsForceUnmountEperm,
            ) {
            Err(io::Error::from_raw_os_error(libc::EPERM))
        } else if force
            && crate::workspace::fault::fires(
                crate::workspace::fault::FaultPoint::ApfsForceUnmountEbusy,
            )
        {
            Err(io::Error::from_raw_os_error(libc::EBUSY))
        } else {
            do_unmount()
        };
        #[cfg(not(feature = "daemon-fault"))]
        let res = do_unmount();
        match res {
            Ok(()) => DetachOutcome::Detached,
            Err(err) => match err.raw_os_error() {
                Some(libc::EINVAL | libc::ENOENT) => DetachOutcome::Detached,
                Some(libc::EBUSY) => {
                    DetachOutcome::Busy(format!("unmount({}): {err}", mount_point.display()))
                }
                _ => DetachOutcome::Failed(format!("unmount({}): {err}", mount_point.display())),
            },
        }
    }

    pub(crate) fn detach_image_checked(
        &self,
        mount_point: &Path,
        expected_vol_dev: Option<&str>,
        dev_node: &str,
        force: bool,
    ) -> DetachOutcome {
        match self.unmount_only_checked(mount_point, expected_vol_dev, force) {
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

    pub(crate) fn eject_device(&self, dev_node: &str, force: bool) -> Result<(), String> {
        layerfs_os::process::detach_disk(dev_node, force, self.helper_wait)
            .map_err(|err| format!("eject {dev_node}: {err}"))
    }

    pub(crate) fn promote_clean_image(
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
        if ws_img.extension().and_then(|e| e.to_str()) != Some("raw")
            || self.ensure_dirs().is_err()
            || self.has_cached_root(root_id)
        {
            return cleanup_src();
        }
        let hex = hex_id(root_id);
        let Ok(_lock) = lock_file(&self.locks_dir().join(format!("{hex}.lock"))) else {
            return cleanup_src();
        };
        if self.has_cached_root(root_id) {
            return cleanup_src();
        }
        let (img_path, man_path) = self.root_paths(root_id);
        let (pid, seq) = (std::process::id(), NEXT_TMP.fetch_add(1, Ordering::Relaxed));
        let tmp_man = self
            .roots_dir()
            .join(format!("{hex}-{pid}-{seq}.promote.manifest"));
        let placed = if keep_source {
            let tmp_img = self.roots_dir().join(format!("{hex}-{pid}-{seq}.tmp.raw"));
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
        if placed && fs::rename(&tmp_man, &man_path).is_ok() {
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
        let mut items: Vec<(SystemTime, PathBuf, PathBuf)> = rd
            .flatten()
            .filter_map(|e| {
                let path = e.path();
                if path.extension().and_then(|x| x.to_str()) != Some("raw") {
                    return None;
                }
                let stem = path.file_stem()?.to_str()?;
                if stem.contains(".tmp") {
                    return None;
                }
                let man = self.roots_dir().join(format!("{stem}.manifest"));
                let mtime = fs::metadata(&man)
                    .or_else(|_| fs::metadata(&path))
                    .and_then(|m| m.modified())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                Some((mtime, path, man))
            })
            .collect();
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

fn eject_images_under(dir: &Path, limit: Duration) {
    let Ok(text) = run_checked_pub(HDIUTIL, &["info"], limit) else {
        return;
    };
    let mut prefixes = vec![dir.to_path_buf()];
    if let Ok(real) = dir.canonicalize() {
        if real != dir {
            prefixes.push(real);
        }
    }
    for block in text.split("================================================") {
        let (mut matched, mut whole, mut mounts) = (false, None, Vec::new());
        for line in block.lines() {
            if let Some(rest) = line
                .strip_prefix("image-path")
                .or_else(|| line.strip_prefix("shadow-path"))
            {
                if let Some((_, val)) = rest.split_once(':') {
                    let p = Path::new(val.trim());
                    matched |= prefixes.iter().any(|pre| p.starts_with(pre));
                }
            }
            let trimmed = line.trim();
            if trimmed.starts_with("/dev/disk") {
                let mut parts = trimmed.split('\t');
                if whole.is_none() {
                    whole = parts.next().map(|s| s.trim().to_owned());
                } else {
                    parts.next();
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
            if let Some(dev) = whole {
                let _ = layerfs_os::process::detach_disk(&dev, true, limit);
            }
        }
    }
}

fn lock_file(path: &Path) -> io::Result<Flock<File>> {
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(path)?;
    Flock::lock(file, FlockArg::LockExclusive).map_err(|(_, errno)| io::Error::from(errno))
}

fn file_mtime(path: &Path) -> SystemTime {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

pub(super) fn touch_lru_checked(path: &Path) -> io::Result<()> {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    layerfs_os::process::set_mtime_nofollow(path, now.as_secs() as i64, now.subsec_nanos())
}

pub(super) fn touch_lru(path: &Path) {
    let _ = touch_lru_checked(path);
}

pub(crate) fn content_cache_key(base: &layerfs_vfs::BaseView) -> ObjectId {
    let mut stream = ObjectId::stream();
    stream.update(b"layerfs-apfs-content-v1\0");
    stream.update(&base.root().inode_table().to_bytes());
    stream.update(&base.root().root_inode().serial().to_le_bytes());
    stream.finish()
}

pub(super) fn hex_id(id: ObjectId) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(64);
    for byte in id.to_bytes() {
        let _ = write!(&mut s, "{byte:02x}");
    }
    s
}

pub(crate) fn run_checked_pub(bin: &str, args: &[&str], limit: Duration) -> Result<String, String> {
    let (code, out, err) = layerfs_os::process::run_command_bounded(bin, args, limit)
        .map_err(|e| format!("{bin}: {e}"))?;
    if code == Some(0) {
        Ok(out)
    } else {
        let text = if err.trim().is_empty() { out } else { err };
        Err(format!("{bin} {}: {}", args.join(" "), text.trim()))
    }
}
