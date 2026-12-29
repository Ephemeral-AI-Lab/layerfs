//! Keeps one mount's dirty pages in the kernel while a test needs them dirty.
//!
//! The kernel gives each FUSE mount its own backing device with a strict
//! dirty limit, and a fresh device's share of that limit is nothing (traced:
//! `bdi_setpoint=0`), so whenever the kernel weighs the mount, which depends
//! on how many pages the dirtying task happens to have dirtied before, it
//! starts background writeback at once. A `min_ratio` of 1 guarantees this
//! one device 1% of the machine's dirty limit, thousands of pages, until the
//! guard is dropped. It does not stop a `sync` or an `msync`.
//!
//! It needs root, `CAP_SYS_ADMIN` and a profile that allows mounting, as the
//! mount tests already have. A container's sysfs is read-only, so a private
//! mount of it is made, remounted writable while the guard lives and put back
//! read-only after. Only this mount's device is written.
//!
//! Taking and dropping the guard run `mount` and `umount`. Their exec closes
//! the descriptors they inherit, and a FUSE close writes that file's dirty
//! pages: take and drop the guard where that does no harm.
use nix::sys::stat::{major, minor};
use std::{
    fs,
    io::ErrorKind,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Command,
};

/// The raised share; dropping it puts the old value back.
pub struct Held {
    sysfs: PathBuf,
    knob: PathBuf,
    remounted: bool,
    previous: Option<String>,
}

fn run(program: &str, args: &[&str], path: &Path) -> Result<(), String> {
    let done = Command::new(program)
        .args(args)
        .arg(path)
        .output()
        .map_err(|error| format!("{program}: {error}"))?;
    if done.status.success() {
        return Ok(());
    }
    Err(String::from_utf8_lossy(&done.stderr).trim().to_owned())
}

/// Returns None only when the kernel rejects the min_ratio write with EINVAL.
pub fn hold_dirty_pages(mount: &Path) -> Result<Option<Held>, String> {
    let device = fs::metadata(mount)
        .map_err(|error| format!("{}: {error}", mount.display()))?
        .dev();
    let sysfs = std::env::temp_dir().join(format!("lfs-hold-dirty-{}", std::process::id()));
    fs::create_dir_all(&sysfs).map_err(|error| format!("{}: {error}", sysfs.display()))?;
    if let Err(refused) = run("mount", &["-t", "sysfs", "none"], &sysfs) {
        let _ = fs::remove_dir(&sysfs);
        return Err(refused);
    }
    let knob = sysfs.join(format!(
        "class/bdi/{}:{}/min_ratio",
        major(device),
        minor(device)
    ));
    let mut held = Held {
        sysfs,
        knob,
        remounted: false,
        previous: None,
    };
    let failed = |error: std::io::Error, knob: &Path| format!("{}: {error}", knob.display());
    let previous = fs::read_to_string(&held.knob).map_err(|e| failed(e, &held.knob))?;
    let mut raised = fs::write(&held.knob, "1");
    if matches!(&raised, Err(e) if e.kind() == ErrorKind::ReadOnlyFilesystem) {
        run("mount", &["-o", "remount,rw"], &held.sysfs)?;
        held.remounted = true;
        raised = fs::write(&held.knob, "1");
    }
    if matches!(&raised, Err(e) if e.raw_os_error() == Some(nix::libc::EINVAL)) {
        eprintln!("NOT_RUN: dirty-page reservation (min_ratio write returned EINVAL)");
        return Ok(None);
    }
    raised.map_err(|e| failed(e, &held.knob))?;
    held.previous = Some(previous.trim().to_owned());
    Ok(Some(held))
}

impl Drop for Held {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take() {
            if let Err(error) = fs::write(&self.knob, &previous) {
                eprintln!(
                    "{} not restored to {previous}: {error}",
                    self.knob.display()
                );
            }
        }
        if self.remounted {
            if let Err(refused) = run("mount", &["-o", "remount,ro"], &self.sysfs) {
                eprintln!("{} left writable: {refused}", self.sysfs.display());
            }
        }
        if let Err(refused) = run("umount", &[], &self.sysfs) {
            eprintln!("{} not unmounted: {refused}", self.sysfs.display());
            return;
        }
        let _ = fs::remove_dir(&self.sysfs);
    }
}
