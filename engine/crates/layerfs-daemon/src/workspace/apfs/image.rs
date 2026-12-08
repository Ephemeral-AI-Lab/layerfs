//! ASIF Case-Sensitive APFS (`APFSX`) base image cache and attach/detach
//! lifecycle for macOS native Workspaces.
use super::{manifest::Manifest, materialize::materialize_root};
use layerfs_content::ObjectId;
use layerfs_vfs::BaseView;
use nix::fcntl::{Flock, FlockArg};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant, SystemTime},
};

const DISKUTIL: &str = "/usr/sbin/diskutil";
const NEWFS_APFS: &str = "/sbin/newfs_apfs";
const MOUNT_APFS: &str = "/sbin/mount_apfs";
const UMOUNT: &str = "/sbin/umount";
const HDIUTIL: &str = "/usr/bin/hdiutil";
const ROUTE_ENV: &str = "LAYERFS_MACOS_ROUTE";
const VIRTUAL_SIZE: &str = "64g";
const MAX_CACHED_ROOTS: usize = 16;
/// macOS `EBUSY` exit code returned by `hdiutil detach` on an in-use volume.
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

#[derive(Clone, Debug)]
pub(crate) struct ApfsCache {
    cache_root: PathBuf,
    work_root: PathBuf,
    helper_wait: Duration,
}

impl ApfsCache {
    pub(crate) fn new(cache_root: PathBuf, work_root: PathBuf, helper_wait: Duration) -> Self {
        Self {
            cache_root,
            work_root,
            helper_wait,
        }
    }

    /// True when the macOS ASIF APFSX toolchain is present and not disabled
    /// via `LAYERFS_MACOS_ROUTE=nfs`.
    pub(crate) fn available() -> bool {
        if std::env::var(ROUTE_ENV).is_ok_and(|v| v.eq_ignore_ascii_case("nfs")) {
            return false;
        }
        Path::new(DISKUTIL).is_file()
            && Path::new(NEWFS_APFS).is_file()
            && Path::new(MOUNT_APFS).is_file()
            && Path::new(UMOUNT).is_file()
            && Path::new(HDIUTIL).is_file()
    }

    pub(crate) fn workspace_image_path(&self, namespace: i64) -> PathBuf {
        self.work_root.join(format!("ws-{namespace}.asif"))
    }

    /// Reclaims stale per-daemon workspace ASIF images left by a previous
    /// crashed daemon of this exact directory.
    pub(crate) fn reclaim_work(&self) -> Vec<String> {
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
            dir.join(format!("{hex}.asif")),
            dir.join(format!("{hex}.manifest")),
        )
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

    fn ensure_template(&self) -> Result<PathBuf, String> {
        self.ensure_dirs()
            .map_err(|e| format!("apfs cache dirs: {e}"))?;
        let template = self.cache_root.join("template.asif");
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
        let tmp_img = self.cache_root.join(format!("template-{pid}-{seq}.asif"));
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
                    "--size",
                    VIRTUAL_SIZE,
                    "--fs",
                    "None",
                    path_str(&tmp_img)?,
                ],
                self.helper_wait,
            )?;
            let out = run_checked(
                DISKUTIL,
                &["image", "attach", "--noMount", path_str(&tmp_img)?],
                self.helper_wait,
            )?;
            let dev = parse_disk_dev(&out)?;
            let fmt_res = run_checked(NEWFS_APFS, &["-e", "-v", "LayerFS", &dev], self.helper_wait);
            let det_res = run_checked(HDIUTIL, &["detach", &dev], self.helper_wait);
            fmt_res?;
            det_res?;
            fs::rename(&tmp_img, &template).map_err(|e| format!("rename template: {e}"))?;
            Ok(())
        })();

        if build.is_err() {
            let _ = fs::remove_file(&tmp_img);
        }
        build?;
        Ok(template)
    }

    /// Returns a cached (or newly materialized) ASIF APFSX base image and its
    /// `Manifest` for `root_id`.
    pub(crate) fn prepare_base(
        &self,
        root_id: ObjectId,
        base: &BaseView,
    ) -> Result<(PathBuf, Manifest), String> {
        self.ensure_dirs()
            .map_err(|e| format!("apfs cache dirs: {e}"))?;
        let (img_path, man_path) = self.root_paths(root_id);
        if img_path.is_file() && man_path.is_file() {
            if let Ok(manifest) = Manifest::read_file(&man_path) {
                touch_lru(&man_path);
                return Ok((img_path, manifest));
            }
        }
        let hex = hex_id(root_id);
        let _lock = lock_file(&self.locks_dir().join(format!("{hex}.lock")))
            .map_err(|e| format!("lock base {hex}: {e}"))?;
        if img_path.is_file() && man_path.is_file() {
            if let Ok(manifest) = Manifest::read_file(&man_path) {
                touch_lru(&man_path);
                return Ok((img_path, manifest));
            }
        }
        let template = self.ensure_template()?;
        let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let tmp_img = self.roots_dir().join(format!("{hex}-{pid}-{seq}.tmp.asif"));
        let tmp_man = self
            .roots_dir()
            .join(format!("{hex}-{pid}-{seq}.tmp.manifest"));
        let tmp_mnt = self.cache_root.join(format!("build-{pid}-{seq}"));
        let _ = fs::remove_file(&tmp_img);
        let _ = fs::remove_file(&tmp_man);
        let _ = fs::remove_dir_all(&tmp_mnt);

        let result = (|| -> Result<Manifest, String> {
            layerfs_os::process::clonefile(&template, &tmp_img)
                .map_err(|e| format!("clonefile template: {e}"))?;
            fs::create_dir_all(&tmp_mnt).map_err(|e| format!("mkdir build mnt: {e}"))?;
            let out = run_checked(
                DISKUTIL,
                &["image", "attach", "--noMount", path_str(&tmp_img)?],
                self.helper_wait,
            )?;
            let (dev, vol) = parse_attached_devs(&out)?;
            let mount_res = run_checked(
                MOUNT_APFS,
                &["-o", "nobrowse,noatime,noowners", &vol, path_str(&tmp_mnt)?],
                self.helper_wait,
            );
            if let Err(err) = mount_res {
                let _ = run_checked(HDIUTIL, &["detach", "-force", &dev], self.helper_wait);
                let _ = fs::remove_dir(&tmp_mnt);
                return Err(err);
            }
            strip_macos_fseventsd(&tmp_mnt);
            let mat_res = materialize_root(base, &tmp_mnt);
            if let Ok(ref manifest) = mat_res {
                if !manifest.entries.contains_key(b".fseventsd".as_slice()) {
                    strip_macos_fseventsd(&tmp_mnt);
                }
            }
            let umnt_res = run_checked(UMOUNT, &[path_str(&tmp_mnt)?], self.helper_wait);
            let det_res = run_checked(HDIUTIL, &["detach", &dev], self.helper_wait);
            let _ = fs::remove_dir(&tmp_mnt);
            let manifest = mat_res?;
            umnt_res?;
            det_res?;

            manifest
                .write_file(&tmp_man)
                .map_err(|e| format!("write manifest: {e}"))?;
            fs::rename(&tmp_img, &img_path).map_err(|e| format!("rename base image: {e}"))?;
            fs::rename(&tmp_man, &man_path).map_err(|e| format!("rename base manifest: {e}"))?;
            self.evict_lru();
            Ok(manifest)
        })();

        if result.is_err() {
            let _ = fs::remove_file(&tmp_img);
            let _ = fs::remove_file(&tmp_man);
            let _ = fs::remove_dir(&tmp_mnt);
        }
        let manifest = result?;
        Ok((img_path, manifest))
    }

    /// Clones `base_asif` to `ws_asif` (CoW) and attaches it directly at
    /// `mount_point`. Returns the attached whole-disk device path (e.g.
    /// `/dev/disk4`).
    pub(crate) fn attach_workspace(
        &self,
        base_asif: &Path,
        ws_asif: &Path,
        mount_point: &Path,
        has_user_fseventsd: bool,
    ) -> Result<String, String> {
        if let Some(parent) = ws_asif.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir apfs work: {e}"))?;
        }
        let _ = fs::remove_file(ws_asif);
        layerfs_os::process::clonefile(base_asif, ws_asif)
            .map_err(|e| format!("clonefile workspace image: {e}"))?;
        let attach = run_checked(
            DISKUTIL,
            &[
                "image",
                "attach",
                "--nobrowse",
                "--mountOptions",
                "nobrowse,noatime",
                "--mountPoint",
                path_str(mount_point)?,
                path_str(ws_asif)?,
            ],
            self.helper_wait,
        );
        match attach {
            Ok(out) => match parse_disk_dev(&out) {
                Ok(dev) => {
                    if !has_user_fseventsd {
                        strip_macos_fseventsd(mount_point);
                    }
                    Ok(dev)
                }
                Err(err) => {
                    let _ = fs::remove_file(ws_asif);
                    Err(err)
                }
            },
            Err(err) => {
                let _ = fs::remove_file(ws_asif);
                Err(err)
            }
        }
    }

    /// Detaches an attached APFSX disk image via `/sbin/umount [-f]` followed
    /// by `hdiutil detach [-force]`. A busy normal `umount` leaves the mount
    /// and backing disk untouched (reversible).
    pub(crate) fn detach_image(
        &self,
        mount_point: &Path,
        dev_node: &str,
        force: bool,
    ) -> DetachOutcome {
        if let Ok(mp) = path_str(mount_point) {
            let uargs: &[&str] = if force { &["-f", mp] } else { &[mp] };
            match run_bounded(UMOUNT, uargs, self.helper_wait) {
                Ok(CmdOut { success: true, .. }) => {}
                Ok(CmdOut {
                    success: false,
                    code,
                    text,
                }) => {
                    let lower = text.to_ascii_lowercase();
                    if lower.contains("not currently mounted")
                        || lower.contains("no such file")
                        || lower.contains("not mounted")
                    {
                        // Already unmounted; still detach the backing disk.
                    } else if code == Some(EBUSY_EXIT)
                        || lower.contains("busy")
                        || lower.contains("in use")
                        || lower.contains("resource")
                    {
                        return DetachOutcome::Busy(text);
                    } else if !force {
                        return DetachOutcome::Failed(text);
                    }
                }
                Err(err) => return DetachOutcome::Failed(err),
            }
        }
        let args: &[&str] = if force {
            &["detach", "-force", dev_node]
        } else {
            &["detach", dev_node]
        };
        match run_bounded(HDIUTIL, args, self.helper_wait) {
            Ok(CmdOut { success: true, .. }) => DetachOutcome::Detached,
            Ok(CmdOut {
                success: false,
                code,
                text,
            }) => {
                let lower = text.to_ascii_lowercase();
                if code == Some(EBUSY_EXIT)
                    || lower.contains("busy")
                    || lower.contains("in use")
                    || lower.contains("resource")
                {
                    DetachOutcome::Busy(text)
                } else if lower.contains("no such file")
                    || lower.contains("not mounted")
                    || lower.contains("couldn't find")
                {
                    DetachOutcome::Detached
                } else {
                    DetachOutcome::Failed(text)
                }
            }
            Err(err) => DetachOutcome::Failed(err),
        }
    }

    /// Promotes a cleanly detached, uncommitted-free Workspace image into the
    /// base-image cache under `root_id`, preserving its exact APFSX inodes.
    pub(crate) fn promote_clean_image(
        &self,
        ws_asif: &Path,
        manifest: &Manifest,
        root_id: ObjectId,
    ) {
        let (img_path, man_path) = self.root_paths(root_id);
        if img_path.is_file() && man_path.is_file() {
            let _ = fs::remove_file(ws_asif);
            return;
        }
        let hex = hex_id(root_id);
        let Ok(_lock) = lock_file(&self.locks_dir().join(format!("{hex}.lock"))) else {
            let _ = fs::remove_file(ws_asif);
            return;
        };
        if img_path.is_file() && man_path.is_file() {
            let _ = fs::remove_file(ws_asif);
            return;
        }
        let tmp_man = self
            .roots_dir()
            .join(format!("{hex}-{}.promote.manifest", std::process::id()));
        if manifest.write_file(&tmp_man).is_ok()
            && fs::rename(ws_asif, &img_path).is_ok()
            && fs::rename(&tmp_man, &man_path).is_ok()
        {
            self.evict_lru();
        } else {
            let _ = fs::remove_file(&tmp_man);
            let _ = fs::remove_file(ws_asif);
        }
    }

    fn evict_lru(&self) {
        let Ok(rd) = fs::read_dir(self.roots_dir()) else {
            return;
        };
        let mut items: Vec<(SystemTime, PathBuf, PathBuf)> = Vec::new();
        for entry in rd.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("asif") {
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
        .ok_or_else(|| format!("unexpected diskutil attach output: {}", output.trim()))?;
    Ok(dev.to_owned())
}

fn parse_attached_devs(output: &str) -> Result<(String, String), String> {
    let whole = parse_disk_dev(output)?;
    let vol = output
        .lines()
        .find(|line| line.contains("Apple_APFS_Volume"))
        .and_then(|line| line.split_whitespace().next())
        .filter(|tok| tok.starts_with("/dev/disk"))
        .ok_or_else(|| format!("missing APFS volume in diskutil output: {}", output.trim()))?;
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
                std::thread::sleep(Duration::from_millis(5));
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
