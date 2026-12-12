//! macOS mount facts the process runtime reads from `mountinfo` on Linux: the
//! mount table (`mount`) and a forced unmount (`umount -f`). Each tool is one
//! run with a fixed path and the C locale, read once; nothing is retried.
//! An inspection read's table ([`mount_table`]) is the same tool under a
//! deadline (layerfs-project#178 security rule 8).
//! The process facts (`proc_pidinfo`, `sysctl`) are `layerfs_os::process`
//! (layerfs-project#112), below the drivers and the home.
use layerfs_os::process::Retained;
use nix::fcntl::{fcntl, FcntlArg, OFlag};
use std::{
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::LazyLock,
    time::{Duration, Instant},
};

const UMOUNT: &str = "/sbin/umount";
const HDIUTIL: &str = "/usr/bin/hdiutil";
const UNMOUNT_WAIT: Duration = Duration::from_secs(60);
/// Bound on one `hdiutil detach` after a confirmed eject failed.
const DETACH_WAIT: Duration = Duration::from_secs(60);
const REAP_WAIT: Duration = Duration::from_secs(5);
const OUTPUT: usize = 2048;

/// Children a `umount` KILL did not release. Their exits
/// are reaped by the shared retained queue
/// ([`layerfs_os::process::Retained`]), never by a second wait here.
static RETAINED: LazyLock<Retained> = LazyLock::new(Retained::default);

/// One tool's standard output, or its failure with what it said.
fn output(program: &str, args: &[&str]) -> io::Result<(bool, String)> {
    let out = Command::new(program)
        .args(args)
        .env_clear()
        .env("LC_ALL", "C")
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .stdin(Stdio::null())
        .output()?;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    ))
}

/// Every mount point now, from `getfsstat(MNT_NOWAIT)` (`<what> on <point> (<options>)`).
pub(crate) fn mount_points() -> io::Result<Vec<PathBuf>> {
    let text = mount_table()?;
    Ok(text.lines().filter_map(mount_point).collect())
}

fn mount_point(line: &str) -> Option<PathBuf> {
    mount_line(line).map(|(point, _)| point)
}

/// One line of `mount`, `<what> on <point> (<type>, <options>)`: the mount
/// point and its filesystem type.
pub(crate) fn mount_line(line: &str) -> Option<(PathBuf, String)> {
    let (_, rest) = line.split_once(" on ")?;
    let (point, said) = rest.rsplit_once(" (")?;
    let fs = said.split([',', ')']).next().unwrap_or("").trim();
    Some((PathBuf::from(point), fs.to_owned()))
}

/// What `mount` prints, for an inspection read: the shared bounded listing
/// ([`layerfs_os::process::mount_table`]). An error means the caller
/// reads without a table.
pub(crate) use layerfs_os::process::mount_table;

/// Forces the mount at `point` off once; a point no longer mounted is done.
/// If `point` was backed by an attached disk image (ASIF APFSX Workspace), the
/// backing disk image device is detached too
/// ([`layerfs_os::process::detach_disk`], once diskarbitrationd saw the
/// unmount) so crashed daemons leak no `/dev/diskN` nodes.
pub(crate) fn force_unmount(point: &Path) -> io::Result<()> {
    RETAINED.reap();
    let image_dev = disk_image_for_mount(point);
    let mut child = Command::new(UMOUNT)
        .arg("-f")
        .arg(point)
        .env_clear()
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stderr = child.stderr.take().and_then(|pipe| {
        // If nonblocking setup fails, drop the pipe rather than risk an
        // unbounded read while stopping a Sandbox.
        fcntl(&pipe, FcntlArg::F_SETFL(OFlag::O_NONBLOCK))
            .ok()
            .map(|_| pipe)
    });
    let mut output = Vec::new();
    let deadline = Instant::now() + UNMOUNT_WAIT;
    let status = loop {
        unmount_output(&mut stderr, &mut output);
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(None) => {
                break Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "umount exceeded 60s",
                ))
            }
            Err(error) => break Err(error),
        }
    };
    let status = match status {
        Ok(status) => status,
        Err(error) => {
            let pid = child.id();
            let kill = match child.kill() {
                Ok(()) => "it was killed".to_owned(),
                Err(error) => format!("killing it failed: {error}"),
            };
            let deadline = Instant::now() + REAP_WAIT;
            let reaped = loop {
                unmount_output(&mut stderr, &mut output);
                match child.try_wait() {
                    Ok(Some(status)) => break Some(status),
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Ok(None) | Err(_) => break None,
                }
            };
            let disposition = match reaped {
                Some(status) => {
                    RETAINED.record(pid, status);
                    format!("exit reaped ({status})")
                }
                None => {
                    RETAINED.retain(child);
                    "exit not observed after 5s; child custody retained (possible kernel wait)"
                        .into()
                }
            };
            return Err(io::Error::new(
                error.kind(),
                format!(
                    "umount -f {}: {error}; process {pid}: {kill}; {disposition}: {}",
                    point.display(),
                    String::from_utf8_lossy(&output).trim()
                ),
            ));
        }
    };
    unmount_output(&mut stderr, &mut output);
    if status.success() || !mount_points()?.iter().any(|p| p == point) {
        if let Some(dev) = image_dev {
            // Sandbox teardown after `umount -f`: a forced detach, yet only
            // once nothing of the disk is mounted and diskarbitrationd saw it.
            let _ = layerfs_os::process::detach_disk(&dev, true, DETACH_WAIT);
        }
        return Ok(());
    }
    Err(io::Error::other(format!(
        "umount -f {}: {status}: {}",
        point.display(),
        String::from_utf8_lossy(&output).trim()
    )))
}

fn unmount_output(stderr: &mut Option<std::process::ChildStderr>, output: &mut Vec<u8>) {
    let Some(pipe) = stderr else { return };
    let mut bytes = [0; OUTPUT];
    if let Ok(count) = pipe.read(&mut bytes) {
        output.extend_from_slice(&bytes[..count.min(OUTPUT - output.len())]);
    }
}

/// If `point` is mounted from an attached macOS disk image, returns the
/// whole-disk `/dev/diskN` node from `hdiutil info` so it can be detached
/// after `umount -f`. Never matches non-image physical disks.
fn disk_image_for_mount(point: &Path) -> Option<String> {
    let table = mount_table().ok()?;
    let dev = table.lines().find_map(|line| {
        let (src, rest) = line.split_once(" on ")?;
        let (mnt, said) = rest.rsplit_once(" (")?;
        let fs = said.split([',', ')']).next().unwrap_or("").trim();
        (Path::new(mnt) == point && fs == "apfs" && src.starts_with("/dev/disk"))
            .then(|| src.to_owned())
    })?;
    let (ok, info) = output(HDIUTIL, &["info"]).ok()?;
    if !ok {
        return None;
    }
    for block in info.split("================================================") {
        let mut whole: Option<String> = None;
        let mut matched = false;
        for line in block.lines() {
            let tok = line.split_whitespace().next().unwrap_or("");
            if tok.starts_with("/dev/disk") {
                if whole.is_none() {
                    whole = Some(tok.to_owned());
                }
                if tok == dev {
                    matched = true;
                }
            }
        }
        if matched {
            return whole;
        }
    }
    None
}

/// Ejects any disk image listed in `hdiutil info` whose backing file lives
/// under `directory` (e.g. left by a crashed/killed daemon before deleting its
/// folder), avoiding orphaned `/dev/diskN` nodes.
pub(crate) fn eject_images_under(directory: &Path) {
    let Ok((true, info)) = output(HDIUTIL, &["info"]) else {
        return;
    };
    let mut prefixes = vec![directory.to_path_buf()];
    if let Ok(real) = directory.canonicalize() {
        if real != directory {
            prefixes.push(real);
        }
    }
    for block in info.split("================================================") {
        let mut matched = false;
        let mut whole: Option<String> = None;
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
            let tok = line.split_whitespace().next().unwrap_or("");
            if tok.starts_with("/dev/disk") && whole.is_none() {
                whole = Some(tok.to_owned());
            }
        }
        if matched {
            if let Some(dev) = whole {
                // A stopped daemon's leftovers: forced, never past a mounted volume.
                let _ = layerfs_os::process::detach_disk(&dev, true, DETACH_WAIT);
            }
        }
    }
}
