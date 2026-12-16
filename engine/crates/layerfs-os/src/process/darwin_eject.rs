//! Confirmed macOS disk-image eject (`DKIOCEJECT` after `diskarbitrationd`
//! sees the unmount, else `hdiutil detach`), leftover image reclaim, and
//! bounded subprocess execution.
use super::{
    darwin::{dkioc_eject, unmount_path},
    darwin_di2::{da_any_mounted, media_within},
    darwin_parse::{mount_table_fast, raw_disk_path},
};
use nix::libc;
use std::{
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{mpsc, Mutex},
    thread,
    time::{Duration, Instant},
};

const MAX_PIPE_CAPTURE: usize = 8 * 1024 * 1024;
const PIPE_COLLECT_WAIT: Duration = Duration::from_millis(50);
const DA_WAIT: Duration = Duration::from_secs(2);
const HDIUTIL: &str = "/usr/bin/hdiutil";

/// The `diskarbitrationd` record probe [`eject_disk`] waits on.
#[doc(hidden)]
pub type DaProbe = fn(&[String]) -> io::Result<bool>;

static DA_PROBE: Mutex<Option<DaProbe>> = Mutex::new(None);

/// Replaces the `diskarbitrationd` record probe [`eject_disk`] waits on (tests only).
#[doc(hidden)]
pub fn set_da_probe_for_test(probe: Option<DaProbe>) {
    *DA_PROBE.lock().unwrap_or_else(|e| e.into_inner()) = probe;
}

fn da_mounted(names: &[String]) -> io::Result<bool> {
    match *DA_PROBE.lock().unwrap_or_else(|e| e.into_inner()) {
        Some(probe) => probe(names),
        None => da_any_mounted(names),
    }
}

/// Ejects `dev_node` with `DKIOCEJECT` once no media of it is mounted and
/// `diskarbitrationd` records no volume path for any of them (up to 2 s).
pub fn eject_disk(dev_node: &str) -> io::Result<()> {
    let raw = raw_disk_path(dev_node)?;
    if !Path::new(&raw).exists() {
        return Err(io::Error::from_raw_os_error(libc::ENOENT));
    }
    let media = media_within(raw.trim_start_matches("/dev/r"))?;
    if any_mounted(&media)? {
        return Err(io::Error::from_raw_os_error(libc::EBUSY));
    }
    let deadline = Instant::now() + DA_WAIT;
    while da_mounted(&media)? {
        if Instant::now() >= deadline || any_mounted(&media)? {
            return Err(io::Error::from_raw_os_error(libc::EBUSY));
        }
        thread::sleep(Duration::from_millis(1));
    }
    dkioc_eject(&raw)
}

/// Detaches `dev_node`: [`eject_disk`] first, else `hdiutil detach` while no
/// media of the disk is mounted.
pub fn detach_disk(dev_node: &str, force: bool, limit: Duration) -> io::Result<()> {
    let refused = match eject_disk(dev_node) {
        Ok(()) => return Ok(()),
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENXIO)) => return Ok(()),
        Err(e) => e,
    };
    let raw = raw_disk_path(dev_node)?;
    if any_mounted(&media_within(raw.trim_start_matches("/dev/r"))?)? {
        return Err(refused);
    }
    let args: &[&str] = if force {
        &["detach", "-force", dev_node]
    } else {
        &["detach", dev_node]
    };
    let (code, out, err) = run_command_bounded(HDIUTIL, args, limit)?;
    let text = if err.trim().is_empty() { out } else { err };
    let lower = text.to_ascii_lowercase();
    match code {
        Some(0) => Ok(()),
        _ if ["no such file", "not mounted", "couldn't find"]
            .iter()
            .any(|g| lower.contains(g)) =>
        {
            Ok(())
        }
        Some(16) => Err(io::Error::new(
            io::ErrorKind::ResourceBusy,
            format!("hdiutil detach {dev_node}: device busy: {}", text.trim()),
        )),
        _ => Err(io::Error::other(format!(
            "hdiutil detach {dev_node}: {}",
            text.trim()
        ))),
    }
}

/// Detaches any disk image listed in `hdiutil info` whose `image-path` or
/// `shadow-path` lies under `dir`. When `unmount_first` is true, forces off any
/// mounted volumes recorded for matched images before detaching.
pub fn eject_images_under(dir: &Path, unmount_first: bool, limit: Duration) {
    let Ok((Some(0), text, _)) = run_command_bounded(HDIUTIL, &["info"], limit) else {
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
            if let Some(val) = line
                .strip_prefix("image-path")
                .or_else(|| line.strip_prefix("shadow-path"))
                .and_then(|r| r.split_once(':').map(|(_, v)| v.trim()))
            {
                matched |= prefixes.iter().any(|pre| Path::new(val).starts_with(pre));
            }
            let trimmed = line.trim();
            if trimmed.starts_with("/dev/disk") {
                let mut parts = trimmed.split('\t');
                let dev = parts.next().map(str::trim);
                if whole.is_none() {
                    whole = dev.map(str::to_owned);
                }
                if unmount_first {
                    if let Some(mp) = parts.nth(1).map(str::trim).filter(|s| !s.is_empty()) {
                        mounts.push(PathBuf::from(mp));
                    }
                }
            }
        }
        if matched {
            for mp in mounts {
                let _ = unmount_path(&mp, true);
            }
            if let Some(dev) = whole {
                let _ = detach_disk(&dev, true, limit);
            }
        }
    }
}

fn any_mounted(names: &[String]) -> io::Result<bool> {
    Ok(mount_table_fast()?.lines().any(|line| {
        line.split_once(" on ")
            .and_then(|(from, _)| from.strip_prefix("/dev/"))
            .is_some_and(|from| names.iter().any(|name| name == from))
    }))
}

fn spawn_pipe_drain<R: Read + Send + 'static>(mut pipe: R) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::sync_channel(1);
    let _ = thread::Builder::new()
        .name("layerfs-pipe-drain".into())
        .spawn(move || {
            let (mut kept, mut scratch) = (Vec::new(), [0u8; 8192]);
            loop {
                match pipe.read(&mut scratch) {
                    Ok(0) => break,
                    Ok(n) => {
                        let room = MAX_PIPE_CAPTURE.saturating_sub(kept.len());
                        if room > 0 {
                            kept.extend_from_slice(&scratch[..n.min(room)]);
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            let _ = tx.send(String::from_utf8_lossy(&kept).into_owned());
        });
    rx
}

/// Runs `program` once under `limit` while concurrently draining stdout and
/// stderr; past `limit` the child is killed and reaped.
pub fn run_command_bounded(
    program: &str,
    args: &[&str],
    limit: Duration,
) -> io::Result<(Option<i32>, String, String)> {
    let mut child = Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let out_rx = child.stdout.take().map(spawn_pipe_drain);
    let err_rx = child.stderr.take().map(spawn_pipe_drain);
    let deadline = Instant::now() + limit;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("{program} exceeded {}s", limit.as_secs()),
            ));
        }
        thread::sleep(Duration::from_millis(2));
    };
    let collect = |rx: Option<mpsc::Receiver<String>>| {
        rx.and_then(|r| r.recv_timeout(PIPE_COLLECT_WAIT).ok())
            .unwrap_or_default()
    };
    Ok((status.code(), collect(out_rx), collect(err_rx)))
}
