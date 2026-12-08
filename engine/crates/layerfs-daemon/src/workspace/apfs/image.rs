//! Sparse raw Case-Sensitive APFS (`APFSX`, `CRawDiskImage`) base image cache
//! and fast attach/mount/unmount/eject lifecycle for macOS native Workspaces.
use super::manifest::Manifest;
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

#[derive(Clone, Debug)]
pub(crate) struct ApfsCache {
    cache_root: PathBuf,
    work_root: PathBuf,
    helper_wait: Duration,
    reaper: Arc<FileReaper>,
}

impl ApfsCache {
    pub(crate) fn new(cache_root: PathBuf, work_root: PathBuf, helper_wait: Duration) -> Self {
        Self {
            cache_root,
            work_root,
            helper_wait,
            reaper: Arc::new(FileReaper::new()),
        }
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

    pub(crate) fn workspace_image_path(&self, namespace: i64) -> PathBuf {
        self.work_root.join(format!("ws-{namespace}.raw"))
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
        (
            dir.join(format!("{hex}.raw")),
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
            let out = run_checked(
                HDIUTIL,
                &[
                    "attach",
                    "-imagekey",
                    "diskimage-class=CRawDiskImage",
                    "-nomount",
                    "-noverify",
                    "-noautofsck",
                    path_str(&tmp_img)?,
                ],
                self.helper_wait,
            )?;
            let dev = parse_disk_dev(&out)?;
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

    /// CoW-clones `src_raw` to `ws_raw` via `clonefile(2)` and attaches it
    /// with `-nomount`. Returns `(whole_disk_dev, apfs_volume_dev)`.
    pub(crate) fn attach_raw(
        &self,
        src_raw: &Path,
        ws_raw: &Path,
    ) -> Result<(String, String), String> {
        if let Some(parent) = ws_raw.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir apfs work: {e}"))?;
        }
        let _ = fs::remove_file(ws_raw);
        layerfs_os::process::clonefile(src_raw, ws_raw)
            .map_err(|e| format!("clonefile workspace image: {e}"))?;
        let attach = run_checked(
            HDIUTIL,
            &[
                "attach",
                "-imagekey",
                "diskimage-class=CRawDiskImage",
                "-nomount",
                "-noverify",
                "-noautofsck",
                path_str(ws_raw)?,
            ],
            self.helper_wait,
        );
        match attach {
            Ok(out) => match parse_attached_devs(&out) {
                Ok(pair) => Ok(pair),
                Err(err) => {
                    if let Ok(dev) = parse_disk_dev(&out) {
                        let _ = self.eject_device(&dev, true);
                    }
                    let _ = fs::remove_file(ws_raw);
                    Err(err)
                }
            },
            Err(err) => {
                let _ = fs::remove_file(ws_raw);
                Err(err)
            }
        }
    }

    /// Mounts an already-attached APFS volume device at `mount_point`.
    /// Passing `union` over a verified-empty mount directory causes macOS
    /// `fseventsd` to skip the mount cleanly (zero `.fseventsd` pollution and
    /// faster clean unmount) while all filesystem operations still execute
    /// exclusively on the upper APFSX volume.
    pub(crate) fn mount_volume(
        &self,
        vol_dev: &str,
        mount_point: &Path,
        has_user_fseventsd: bool,
    ) -> Result<(), String> {
        let empty_dir = fs::read_dir(mount_point).is_ok_and(|mut rd| rd.next().is_none());
        let opts = if empty_dir {
            "nobrowse,noatime,noowners,union"
        } else {
            "nobrowse,noatime,noowners"
        };
        run_checked(
            MOUNT_APFS,
            &["-o", opts, vol_dev, path_str(mount_point)?],
            self.helper_wait,
        )?;
        if !has_user_fseventsd {
            strip_macos_fseventsd(mount_point);
        }
        Ok(())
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
        match layerfs_os::process::unmount_path(mount_point, force) {
            Ok(()) => {}
            Err(err) => match err.raw_os_error() {
                Some(libc::EINVAL) | Some(libc::ENOENT) => {
                    // Already unmounted; still eject the backing virtual disk.
                }
                Some(libc::EBUSY) => {
                    return DetachOutcome::Busy(format!(
                        "unmount({}): {err}",
                        mount_point.display()
                    ));
                }
                _ if !force => {
                    return DetachOutcome::Failed(format!(
                        "unmount({}): {err}",
                        mount_point.display()
                    ));
                }
                _ => {}
            },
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

    /// Promotes a cleanly detached, unmodified Workspace image into the base
    /// cache under `root_id`, preserving its exact APFSX inodes.
    pub(crate) fn promote_clean_image(
        &self,
        ws_raw: &Path,
        manifest: &Manifest,
        root_id: ObjectId,
    ) {
        if self.ensure_dirs().is_err() {
            let _ = fs::remove_file(ws_raw);
            return;
        }
        let (img_path, man_path) = self.root_paths(root_id);
        if img_path.is_file() && man_path.is_file() {
            let _ = fs::remove_file(ws_raw);
            return;
        }
        let hex = hex_id(root_id);
        let Ok(_lock) = lock_file(&self.locks_dir().join(format!("{hex}.lock"))) else {
            let _ = fs::remove_file(ws_raw);
            return;
        };
        if img_path.is_file() && man_path.is_file() {
            let _ = fs::remove_file(ws_raw);
            return;
        }
        let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let tmp_man = self.roots_dir().join(format!(
            "{hex}-{}-{seq}.promote.manifest",
            std::process::id()
        ));
        if manifest.write_file(&tmp_man).is_ok()
            && fs::rename(ws_raw, &img_path).is_ok()
            && fs::rename(&tmp_man, &man_path).is_ok()
        {
            self.evict_lru();
        } else {
            let _ = fs::remove_file(&tmp_man);
            let _ = fs::remove_file(ws_raw);
        }
    }

    fn evict_lru(&self) {
        let Ok(rd) = fs::read_dir(self.roots_dir()) else {
            return;
        };
        let mut items: Vec<(SystemTime, PathBuf, PathBuf)> = Vec::new();
        for entry in rd.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("raw") {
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
            if let Some(rest) = line.strip_prefix("image-path") {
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

/// True when `path` is a macOS `fseventsd`-injected `.fseventsd` directory
/// containing only `fseventsd` metadata files (never user files).
pub(crate) fn is_macos_fseventsd_dir(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_dir() {
        return false;
    }
    let Ok(rd) = fs::read_dir(path) else {
        return false;
    };
    for entry in rd {
        let Ok(entry) = entry else { return false };
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return false;
        };
        let is_fse_file = name == "fseventsd-uuid"
            || name == "no_log"
            || (name.len() == 16 && name.bytes().all(|b| b.is_ascii_hexdigit()));
        if !is_fse_file {
            return false;
        }
    }
    true
}

/// Removes the `.fseventsd` directory macOS `fseventsd` creates once on volume
/// mount; once removed, `fseventsd` never recreates it for that mount.
pub(crate) fn strip_macos_fseventsd(mount_point: &Path) {
    let fsev = mount_point.join(".fseventsd");
    if is_macos_fseventsd_dir(&fsev) {
        let _ = fs::remove_dir_all(&fsev);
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

fn parse_disk_dev(output: &str) -> Result<String, String> {
    let dev = output
        .lines()
        .find_map(|line| line.split_whitespace().next())
        .filter(|tok| tok.starts_with("/dev/disk"))
        .ok_or_else(|| format!("unexpected attach output: {}", output.trim()))?;
    Ok(dev.to_owned())
}

fn parse_attached_devs(output: &str) -> Result<(String, String), String> {
    let whole = parse_disk_dev(output)?;
    let vol = output
        .lines()
        .find(|line| {
            line.contains("41504653-0000-11AA-AA11-0030654") || line.contains("Apple_APFS_Volume")
        })
        .and_then(|line| line.split_whitespace().next())
        .filter(|tok| tok.starts_with("/dev/disk"))
        .or_else(|| {
            output
                .lines()
                .rev()
                .filter_map(|line| line.split_whitespace().next())
                .find(|tok| tok.starts_with("/dev/disk") && tok.contains('s'))
        })
        .ok_or_else(|| format!("missing APFS volume in attach output: {}", output.trim()))?;
    Ok((whole, vol.to_owned()))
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
