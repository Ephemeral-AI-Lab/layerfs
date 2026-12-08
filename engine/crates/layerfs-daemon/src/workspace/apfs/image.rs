//! Case-Sensitive APFS (`APFSX`, DiskImages2) base image cache and in-process
//! attach / `union -> update` mount / unmount / eject lifecycle for macOS.
use super::{manifest::Manifest, pool::ApfsPool, synth_template::ApfsTemplate};
use layerfs_content::ObjectId;
use nix::fcntl::{Flock, FlockArg};
use nix::libc;
use std::{
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime},
};

const NEWFS_APFS: &str = "/sbin/newfs_apfs";
const MOUNT_APFS: &str = "/sbin/mount_apfs";
const DISKUTIL: &str = "/usr/sbin/diskutil";
const HDIUTIL: &str = "/usr/bin/hdiutil";
const ROUTE_ENV: &str = "LAYERFS_MACOS_ROUTE";
/// Sparse virtual capacity of each APFSX image (~4 MiB physical when empty).
const VIRTUAL_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const MAX_CACHED_ROOTS: usize = 16;
const EBUSY_EXIT: i32 = 16;

static NEXT_TMP: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
pub(crate) enum DetachOutcome {
    Detached,
    Busy(String),
    Failed(String),
}

struct CmdOut {
    success: bool,
    code: Option<i32>,
    text: String,
}

struct ReaperInner {
    tx: Option<mpsc::Sender<PathBuf>>,
    handle: Option<JoinHandle<()>>,
}

struct FileReaper {
    inner: Mutex<ReaperInner>,
}

impl FileReaper {
    fn new() -> Self {
        Self {
            inner: Mutex::new(ReaperInner {
                tx: None,
                handle: None,
            }),
        }
    }

    fn unlink(&self, path: PathBuf) {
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

type CachedTemplate = Arc<Mutex<Option<(PathBuf, Arc<ApfsTemplate>)>>>;

#[derive(Clone)]
pub(crate) struct ApfsCache {
    cache_root: PathBuf,
    work_root: PathBuf,
    helper_wait: Duration,
    reaper: Arc<FileReaper>,
    template_parsed: CachedTemplate,
    pool: Arc<ApfsPool>,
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
        Self {
            cache_root,
            work_root,
            helper_wait,
            reaper: Arc::new(FileReaper::new()),
            template_parsed: Arc::new(Mutex::new(None)),
            pool: Arc::new(ApfsPool::new(helper_wait)),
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

    pub(crate) fn workspace_image_path(&self, namespace: i64, ext: &str) -> PathBuf {
        self.work_root.join(format!("ws-{namespace}.{ext}"))
    }

    /// Reclaims stale per-daemon workspace images left by a previous crashed
    /// daemon of this exact directory, ejecting any attached disk devices
    /// before removing backing files.
    pub(crate) fn reclaim_work(&self) -> Vec<String> {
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

    /// Ensures the blank formatted Case-Sensitive APFS sparse raw template
    /// exists once per machine cache (~4 MiB on disk).
    pub(crate) fn ensure_template(&self) -> Result<PathBuf, String> {
        self.ensure_dirs()
            .map_err(|e| format!("apfs cache dirs: {e}"))?;
        let template = self.cache_root.join("template.raw");
        if template.is_file() {
            return Ok(template);
        }
        let _lock = lock_file(&self.locks_dir().join("template.lock"))
            .map_err(|e| format!("lock template: {e}"))?;
        if template.is_file() {
            return Ok(template);
        }
        let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let tmp_img = self.cache_root.join(format!("template-{pid}-{seq}.raw"));
        let _ = fs::remove_file(&tmp_img);

        let build = (|| -> Result<(), String> {
            let file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&tmp_img)
                .map_err(|e| format!("create template raw: {e}"))?;
            file.set_len(VIRTUAL_BYTES)
                .map_err(|e| format!("size template raw: {e}"))?;
            drop(file);
            let (dev, _) = layerfs_os::process::di2_attach(path_str(&tmp_img)?, None, false)
                .map_err(|e| format!("di2 attach template raw: {e}"))?;
            let fmt_res = run_checked(NEWFS_APFS, &["-e", "-v", "LayerFS", &dev], self.helper_wait);
            let ej_res = self.eject_device(&dev, false);
            fmt_res?;
            ej_res?;
            fs::rename(&tmp_img, &template).map_err(|e| format!("rename template: {e}"))?;
            Ok(())
        })();

        if build.is_err() {
            let _ = fs::remove_file(&tmp_img);
        }
        build?;
        Ok(template)
    }

    /// Loads and caches the parsed sparse blocks of `template.raw` in memory.
    pub(crate) fn load_template(&self) -> Result<(PathBuf, Arc<ApfsTemplate>), String> {
        if let Ok(guard) = self.template_parsed.lock() {
            if let Some((path, tpl)) = guard.as_ref() {
                if path.is_file() {
                    return Ok((path.clone(), tpl.clone()));
                }
            }
        }
        let path = self.ensure_template()?;
        let tpl = Arc::new(ApfsTemplate::load(&path)?);
        if let Ok(mut guard) = self.template_parsed.lock() {
            *guard = Some((path.clone(), tpl.clone()));
        }
        Ok((path, tpl))
    }

    /// Ensures the blank formatted Case-Sensitive 16 KiB Apple-Silicon-aligned
    /// APFS ASIF template exists once per machine cache (gives ~2.3x faster
    /// sequential writes than native APFS on empty/tiny roots).
    /// Falls back cleanly to `template.raw` when `diskutil image create` is
    /// unavailable on the host macOS version.
    pub(crate) fn ensure_asif_template(&self) -> Result<(PathBuf, &'static str), String> {
        self.ensure_dirs()
            .map_err(|e| format!("apfs cache dirs: {e}"))?;
        let template = self.cache_root.join("template-16k.asif");
        if template.is_file() {
            return Ok((template, "asif"));
        }
        if !Path::new(DISKUTIL).is_file() {
            return Ok((self.ensure_template()?, "raw"));
        }
        let _lock = lock_file(&self.locks_dir().join("template-16k-asif.lock"))
            .map_err(|e| format!("lock asif template: {e}"))?;
        if template.is_file() {
            return Ok((template, "asif"));
        }
        let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let tmp_img = self
            .cache_root
            .join(format!("template-16k-{pid}-{seq}.asif"));
        let _ = fs::remove_file(&tmp_img);

        let build = (|| -> Result<(), String> {
            run_checked(
                DISKUTIL,
                &[
                    "image",
                    "create",
                    "blank",
                    "--format",
                    "ASIF",
                    "-s",
                    "64g",
                    path_str(&tmp_img)?,
                ],
                self.helper_wait,
            )?;
            let (dev, _) = layerfs_os::process::di2_attach(path_str(&tmp_img)?, None, false)
                .map_err(|e| format!("di2 attach template asif: {e}"))?;
            let fmt_res = run_checked(
                NEWFS_APFS,
                &["-e", "-b", "16384", "-v", "LayerFS", &dev],
                self.helper_wait,
            );
            let ej_res = self.eject_device(&dev, false);
            fmt_res?;
            ej_res?;
            fs::rename(&tmp_img, &template).map_err(|e| format!("rename asif template: {e}"))?;
            Ok(())
        })();

        if build.is_err() {
            let _ = fs::remove_file(&tmp_img);
            return Ok((self.ensure_template()?, "raw"));
        }
        Ok((template, "asif"))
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
        match layerfs_os::process::di2_attach(path_str(ws_img)?, None, true) {
            Ok((whole, Some(vol))) => Ok((whole, vol)),
            Ok((whole, None)) => {
                let _ = self.eject_device(&whole, true);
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
        match layerfs_os::process::di2_attach(url, Some(ws_shadow), true) {
            Ok((whole, Some(vol))) => Ok((whole, vol)),
            Ok((whole, None)) => {
                let _ = self.eject_device(&whole, true);
                let _ = fs::remove_file(ws_shadow);
                Err(format!("no APFS volume found for {whole}"))
            }
            Err(err) => {
                let _ = fs::remove_file(ws_shadow);
                Err(format!("di2 lazy attach {url}: {err}"))
            }
        }
    }

    /// Mounts an already-attached APFS volume device at `mount_point`.
    /// When `mount_point` is empty, mounts with `union` so macOS `fseventsd`
    /// skips the volume (zero `.fseventsd` pollution). When `clear_union` is
    /// true (freshly attached volumes with a new UUID), immediately calls
    /// `mount_apfs -o update,...` to clear `MNT_UNION` and restore 1.00x
    /// non-union APFS metadata speed; reused/parked volumes keep `union` so
    /// fast remounts never race `fseventsd` into writing `/.fseventsd`.
    pub(crate) fn mount_volume(
        &self,
        vol_dev: &str,
        mount_point: &Path,
        clear_union: bool,
    ) -> Result<(), String> {
        let mnt_str = path_str(mount_point)?;
        let empty_dir = fs::read_dir(mount_point).is_ok_and(|mut rd| rd.next().is_none());
        if empty_dir {
            run_checked(
                MOUNT_APFS,
                &["-o", "nobrowse,noatime,noowners,union", vol_dev, mnt_str],
                self.helper_wait,
            )?;
            if clear_union {
                let _ = run_bounded(
                    MOUNT_APFS,
                    &["-o", "update,nobrowse,noatime,noowners", vol_dev, mnt_str],
                    self.helper_wait,
                );
            }
        } else {
            run_checked(
                MOUNT_APFS,
                &["-o", "nobrowse,noatime,noowners", vol_dev, mnt_str],
                self.helper_wait,
            )?;
        }
        Ok(())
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

    /// Unmounts `mount_point` via `unmount(2)` and ejects `dev_node` via
    /// `DKIOCEJECT` (falling back to `hdiutil detach` only if the kernel raw
    /// device reports busy/error after unmount already succeeded).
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

    /// Ejects an unmounted virtual disk device via direct `DKIOCEJECT`, with a
    /// fallback to `hdiutil detach [-force]` if the raw device was transiently
    /// held open by `diskarbitrationd`.
    pub(crate) fn eject_device(&self, dev_node: &str, force: bool) -> Result<(), String> {
        match layerfs_os::process::eject_disk(dev_node) {
            Ok(()) => return Ok(()),
            Err(err) if matches!(err.raw_os_error(), Some(libc::ENOENT) | Some(libc::ENXIO)) => {
                return Ok(());
            }
            Err(_) => {}
        }
        let args: &[&str] = if force {
            &["detach", "-force", dev_node]
        } else {
            &["detach", dev_node]
        };
        match run_bounded(HDIUTIL, args, self.helper_wait) {
            Ok(CmdOut { success: true, .. }) => Ok(()),
            Ok(CmdOut {
                success: false,
                code,
                text,
            }) => {
                let lower = text.to_ascii_lowercase();
                if lower.contains("no such file")
                    || lower.contains("not mounted")
                    || lower.contains("couldn't find")
                {
                    Ok(())
                } else if code == Some(EBUSY_EXIT) {
                    Err(format!("device busy: {text}"))
                } else {
                    Err(text)
                }
            }
            Err(err) => Err(err),
        }
    }

    /// Promotes an unmounted clean Workspace image into `apfs-cache/roots/` via
    /// `clonefile(2)`, keeping `ws_img` intact so the caller can also park it in
    /// the daemon's warm volume cache.
    pub(crate) fn promote_clean_image_cloned(
        &self,
        ws_img: &Path,
        manifest: &Manifest,
        root_id: ObjectId,
    ) {
        let ext = match ws_img.extension().and_then(|e| e.to_str()) {
            Some("asif") => "asif",
            Some("raw") => "raw",
            _ => return,
        };
        if self.ensure_dirs().is_err() || self.has_cached_root(root_id) {
            return;
        }
        let hex = hex_id(root_id);
        let Ok(_lock) = lock_file(&self.locks_dir().join(format!("{hex}.lock"))) else {
            return;
        };
        if self.has_cached_root(root_id) {
            return;
        }
        let (img_path, man_path) = self.root_paths_with_ext(root_id, ext);
        let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let tmp_img = self
            .roots_dir()
            .join(format!("{hex}-{pid}-{seq}.tmp.{ext}"));
        let tmp_man = self
            .roots_dir()
            .join(format!("{hex}-{pid}-{seq}.promote.manifest"));
        let _ = fs::remove_file(&tmp_img);
        if layerfs_os::process::clonefile(ws_img, &tmp_img).is_ok()
            && manifest.write_file(&tmp_man).is_ok()
            && fs::rename(&tmp_img, &img_path).is_ok()
            && fs::rename(&tmp_man, &man_path).is_ok()
        {
            self.evict_lru();
        } else {
            let _ = fs::remove_file(&tmp_img);
            let _ = fs::remove_file(&tmp_man);
        }
    }

    /// Promotes a cleanly detached, unmodified Workspace image into the base
    /// cache under `root_id`, preserving its exact APFSX inodes.
    pub(crate) fn promote_clean_image(
        &self,
        ws_img: &Path,
        manifest: &Manifest,
        root_id: ObjectId,
    ) {
        let ext = match ws_img.extension().and_then(|e| e.to_str()) {
            Some("asif") => "asif",
            Some("raw") => "raw",
            _ => {
                let _ = fs::remove_file(ws_img);
                return;
            }
        };
        if self.ensure_dirs().is_err() {
            let _ = fs::remove_file(ws_img);
            return;
        }
        if self.has_cached_root(root_id) {
            let _ = fs::remove_file(ws_img);
            return;
        }
        let hex = hex_id(root_id);
        let Ok(_lock) = lock_file(&self.locks_dir().join(format!("{hex}.lock"))) else {
            let _ = fs::remove_file(ws_img);
            return;
        };
        if self.has_cached_root(root_id) {
            let _ = fs::remove_file(ws_img);
            return;
        }
        let (img_path, man_path) = self.root_paths_with_ext(root_id, ext);
        let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let tmp_man = self.roots_dir().join(format!(
            "{hex}-{}-{seq}.promote.manifest",
            std::process::id()
        ));
        if manifest.write_file(&tmp_man).is_ok()
            && fs::rename(ws_img, &img_path).is_ok()
            && fs::rename(&tmp_man, &man_path).is_ok()
        {
            self.evict_lru();
        } else {
            let _ = fs::remove_file(&tmp_man);
            let _ = fs::remove_file(ws_img);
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
            if let Some(dev) = whole {
                if layerfs_os::process::eject_disk(&dev).is_err() {
                    let _ = run_bounded(HDIUTIL, &["detach", "-force", &dev], limit);
                }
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
        code: status.code(),
        text,
    })
}
