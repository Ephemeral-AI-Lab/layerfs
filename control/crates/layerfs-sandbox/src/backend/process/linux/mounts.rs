//! Kernel mounts a host-mode daemon left on Linux (the host environment):
//! its daemon mounts as this user through the setuid `fusermount3`, so its
//! mounts are in this kernel's one mount table and stay there ("transport
//! endpoint is not connected") once it is gone, until taken off. The table
//! is `/proc/self/mountinfo` (shared with the namespaces backend), and a
//! mount comes off with `fusermount3 -u`, or for a dead daemon's lazily
//! with `fusermount3 -uz`, one bounded run each; nothing is retried.
use layerfs_os::process::Retained;
use std::{
    io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::LazyLock,
    time::{Duration, Instant},
};

/// How long one `fusermount3` may run before it is killed.
const HELPER_WAIT: Duration = Duration::from_secs(10);
/// How long a killed `fusermount3` gets to be reaped.
const REAP_WAIT: Duration = Duration::from_secs(5);

/// Children a `fusermount3` KILL did not release, reaped later by the
/// shared retained queue, never by a second wait here.
static RETAINED: LazyLock<Retained> = LazyLock::new(Retained::default);

/// Mount points at or under `directory`, deepest first, from this
/// process's mount table; with its `workspaces` link's target (the
/// environment's mount home) too.
pub(crate) fn under(directory: &Path) -> io::Result<Vec<PathBuf>> {
    let mut found = crate::backend::namespaces::linux::mounts::under(directory)?;
    if let Some(home) = linked_home(directory) {
        found.extend(crate::backend::namespaces::linux::mounts::under(&home)?);
    }
    found.sort_by_key(|point| std::cmp::Reverse(point.components().count()));
    found.dedup();
    Ok(found)
}

/// Takes every mount under `directory` off once (`fusermount3 -u`, and
/// `-uz` for one still there, which a live daemon's busy mount can be),
/// then checks that none is left and removes each empty folder of a linked
/// mount home once (`rmdir`, which never enters a mount).
pub(crate) fn detach(directory: &Path) -> io::Result<()> {
    for point in under(directory)? {
        if unmount(&point, false).is_err() || still_mounted(&point)? {
            unmount(&point, true)?;
        }
    }
    if !under(directory)?.is_empty() {
        return Err(io::Error::other(
            "a mount under the host environment remains",
        ));
    }
    if let Some(home) = linked_home(directory) {
        if let Ok(entries) = std::fs::read_dir(&home) {
            for entry in entries.flatten() {
                drop(std::fs::remove_dir(entry.path()));
            }
        }
    }
    Ok(())
}

/// Clears the mount points `points` a host daemon found dead left: each
/// one still in the mount table is detached lazily once (`fusermount3
/// -uz`: its daemon cannot answer, so a plain unmount could wait on it),
/// none may remain, then each folder in the environment's mount home
/// `home` is removed once (`rmdir`; one gone or not empty is left). A
/// `--path` folder is the caller's and stays.
pub(crate) fn clear(points: &[PathBuf], home: &Path) -> io::Result<()> {
    for point in points {
        if still_mounted(point)? {
            unmount(point, true)?;
        }
    }
    for point in points {
        if still_mounted(point)? {
            return Err(io::Error::other(format!(
                "{} of the dead daemon stays mounted",
                point.display()
            )));
        }
    }
    let real = home.canonicalize().ok();
    let in_home = |point: &&PathBuf| {
        point.starts_with(home) || real.as_deref().is_some_and(|r| point.starts_with(r))
    };
    for point in points.iter().filter(in_home) {
        drop(std::fs::remove_dir(point));
    }
    Ok(())
}

/// The mount points of `points` in the mount table now, each matched as
/// [`still_mounted`] matches it.
pub(crate) fn mounted(points: &[PathBuf]) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for point in points {
        if still_mounted(point)? {
            found.push(point.clone());
        }
    }
    Ok(found)
}

/// Whether `point` is a mount point now, matched by its path or by its
/// folder's real path and its own name (the table names real paths): the
/// point itself is never resolved or `stat`ed, which can block on a FUSE
/// mount whose daemon hangs.
fn still_mounted(point: &Path) -> io::Result<bool> {
    let table = std::fs::read_to_string("/proc/self/mountinfo")?;
    let real = (point.parent().and_then(|parent| parent.canonicalize().ok()))
        .zip(point.file_name())
        .map(|(parent, name)| parent.join(name));
    Ok(crate::backend::namespaces::linux::mounts::table(&table)
        .iter()
        .any(|(_, at, _)| at == point || real.as_deref() == Some(at.as_path())))
}

/// One `fusermount3 -u` (`lazy`: `-uz`) of `point`, bounded by
/// [`HELPER_WAIT`]; a point no longer mounted is done.
fn unmount(point: &Path, lazy: bool) -> io::Result<()> {
    RETAINED.reap();
    let mut child = Command::new("fusermount3")
        .arg(if lazy { "-uz" } else { "-u" })
        .arg("--")
        .arg(point)
        .env_clear()
        .env("LC_ALL", "C")
        .env("PATH", crate::spawn::search_path::host_search_path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let deadline = Instant::now() + HELPER_WAIT;
    let status = loop {
        match child.try_wait()? {
            Some(status) => break status,
            None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            None => {
                let pid = child.id();
                let _ = child.kill();
                let reap = Instant::now() + REAP_WAIT;
                loop {
                    match child.try_wait() {
                        Ok(Some(status)) => {
                            RETAINED.record(pid, status);
                            break;
                        }
                        Ok(None) if Instant::now() < reap => {
                            std::thread::sleep(Duration::from_millis(5))
                        }
                        _ => {
                            RETAINED.retain(child);
                            break;
                        }
                    }
                }
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "fusermount3 of {} ran past 10 s and was killed",
                        point.display()
                    ),
                ));
            }
        }
    };
    let mut said = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        use std::io::Read;
        let _ = (&mut pipe).take(2048).read_to_string(&mut said);
    }
    if status.success() || !still_mounted(point)? {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "fusermount3 {} {}: {status}: {}",
        if lazy { "-uz" } else { "-u" },
        point.display(),
        said.trim()
    )))
}

/// The target of `directory`'s `workspaces` when it is a link: the
/// environment's mount home. Read, never followed further.
fn linked_home(directory: &Path) -> Option<PathBuf> {
    std::fs::read_link(directory.join("workspaces"))
        .ok()
        .filter(|home| home.is_absolute())
}
