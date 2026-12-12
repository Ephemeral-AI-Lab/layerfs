//! Shared macOS APFS sparse-raw template build and device ejection helpers
//! used by both `layerfs-daemon` and `layerfs-sandbox` pre-staging.
use nix::fcntl::{Flock, FlockArg};
use nix::libc;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

const NEWFS_APFS: &str = "/sbin/newfs_apfs";
const HDIUTIL: &str = "/usr/bin/hdiutil";
const EBUSY_EXIT: i32 = 16;

static NEXT_TMP: AtomicU64 = AtomicU64::new(1);

struct CmdOut {
    success: bool,
    code: Option<i32>,
    text: String,
}

/// Ensures `<cache_root>` and its `roots/` and `locks/` subdirectories exist.
pub fn ensure_apfs_cache_dirs(cache_root: &Path) -> io::Result<()> {
    fs::create_dir_all(cache_root)?;
    fs::create_dir_all(cache_root.join("roots"))?;
    fs::create_dir_all(cache_root.join("locks"))?;
    let marker = cache_root.join(".metadata_never_index");
    if !marker.exists() {
        let _ = File::create(&marker);
    }
    Ok(())
}

/// Ensures a formatted Case-Sensitive APFS sparse raw template exists at
/// `<cache_root>/<file_name>`, formatting a temporary image under `work_dir`
/// while holding `<cache_root>/locks/<lock_name>` before renaming into place.
pub fn ensure_apfs_template(
    cache_root: &Path,
    work_dir: &Path,
    file_name: &str,
    lock_name: &str,
    virtual_bytes: u64,
    block_size: Option<u32>,
    wait: Duration,
) -> Result<PathBuf, String> {
    ensure_apfs_cache_dirs(cache_root).map_err(|e| format!("apfs cache dirs: {e}"))?;
    let template = cache_root.join(file_name);
    if template.is_file() {
        return Ok(template);
    }
    let _lock = lock_file(&cache_root.join("locks").join(lock_name))
        .map_err(|e| format!("lock template: {e}"))?;
    if template.is_file() {
        return Ok(template);
    }
    fs::create_dir_all(work_dir).map_err(|e| format!("apfs work dir: {e}"))?;
    let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_img = work_dir.join(format!("{file_name}-{pid}-{seq}.tmp.raw"));
    let _ = fs::remove_file(&tmp_img);

    let build = (|| -> Result<(), String> {
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_img)
            .map_err(|e| format!("create template raw: {e}"))?;
        file.set_len(virtual_bytes)
            .map_err(|e| format!("size template raw: {e}"))?;
        drop(file);
        let tmp_str = tmp_img
            .to_str()
            .ok_or_else(|| format!("non-utf8 path {}", tmp_img.display()))?;
        let (dev, _) = super::di2_attach(tmp_str, None, false)
            .map_err(|e| format!("di2 attach template raw: {e}"))?;
        let fmt_res = if let Some(bs) = block_size {
            let bs_str = bs.to_string();
            run_checked(
                NEWFS_APFS,
                &["-e", "-b", &bs_str, "-v", "LayerFS", &dev],
                wait,
            )
        } else {
            run_checked(NEWFS_APFS, &["-e", "-v", "LayerFS", &dev], wait)
        };
        let ej_res = eject_apfs_device(&dev, false, wait);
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

/// Ejects an unmounted virtual disk device via direct `DKIOCEJECT`, falling
/// back to `hdiutil detach [-force]` on transient raw-device errors.
pub fn eject_apfs_device(dev_node: &str, force: bool, limit: Duration) -> Result<(), String> {
    match super::eject_disk(dev_node) {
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
    match run_bounded(HDIUTIL, args, limit) {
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

fn lock_file(path: &Path) -> io::Result<Flock<File>> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    Flock::lock(file, FlockArg::LockExclusive).map_err(|(_, errno)| io::Error::from(errno))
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
