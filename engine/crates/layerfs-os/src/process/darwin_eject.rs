//! The one way an attached macOS disk image leaves: eject it only once
//! nothing backed by it is mounted and `diskarbitrationd` has seen the
//! unmount. `unmount(2)` returns before `diskarbitrationd` handles the
//! unmount; a raw `DKIOCEJECT` inside that window removes a disk whose
//! volume it still records as mounted, so it lists the volume as dangling
//! and `DiskArbitrationAgent` shows "Disk Not Ejected Properly".
use super::{
    darwin::dkioc_eject,
    darwin_di2::{da_any_mounted, media_within},
    darwin_parse::{mount_table_fast, raw_disk_path},
};
use nix::libc;
use std::{
    io::{self, Read},
    path::Path,
    process::{Command, Stdio},
    sync::{mpsc, Mutex},
    thread,
    time::{Duration, Instant},
};

/// Maximum bytes kept per stream by [`run_command_bounded`]; excess bytes are
/// drained and discarded so a verbose child never blocks on a full pipe buffer.
const MAX_PIPE_CAPTURE: usize = 8 * 1024 * 1024;
/// Post-exit bound waiting for pipe reader threads (a lingering grandchild may
/// keep a pipe open after the child exited).
const PIPE_COLLECT_WAIT: Duration = Duration::from_millis(50);

/// How long `diskarbitrationd` may take to see an unmount (a few ms normally).
const DA_WAIT: Duration = Duration::from_secs(2);
const HDIUTIL: &str = "/usr/bin/hdiutil";

/// The `diskarbitrationd` record probe [`eject_disk`] waits on: whether any
/// of the media `names` still has a mounted volume path.
#[doc(hidden)]
pub type DaProbe = fn(&[String]) -> io::Result<bool>;

/// The probe in force; `None` means the real [`da_any_mounted`].
static DA_PROBE: Mutex<Option<DaProbe>> = Mutex::new(None);

/// Replaces the `diskarbitrationd` record probe [`eject_disk`] waits on, for
/// a test that needs a record it cannot make a real `diskarbitrationd` hold
/// (production never sets it).
#[doc(hidden)]
pub fn set_da_probe_for_test(probe: Option<DaProbe>) {
    *DA_PROBE.lock().unwrap_or_else(|poison| poison.into_inner()) = probe;
}

/// Whether `diskarbitrationd` still records a mounted volume path for any of
/// the media `names`, through the probe in force.
fn da_mounted(names: &[String]) -> io::Result<bool> {
    let probe = *DA_PROBE.lock().unwrap_or_else(|poison| poison.into_inner());
    match probe {
        Some(probe) => probe(names),
        None => da_any_mounted(names),
    }
}

/// Ejects the attached disk image `dev_node` (`/dev/diskN` or `/dev/rdiskN`)
/// with `DKIOCEJECT` once no media of it (its APFS container and volumes) is
/// in the kernel mount table and `diskarbitrationd` records no volume path
/// for any of them, waiting up to 2 s for `diskarbitrationd`. A mounted
/// volume, or one `diskarbitrationd` still records after the wait, fails
/// `EBUSY` and nothing is ejected; a device already gone fails `ENOENT`.
pub fn eject_disk(dev_node: &str) -> io::Result<()> {
    let raw = raw_disk_path(dev_node)?;
    if !Path::new(&raw).exists() {
        return Err(io::Error::from_raw_os_error(libc::ENOENT));
    }
    let media = media_within(raw.trim_start_matches("/dev/r"))?;
    if any_mounted(&media)? {
        return Err(busy());
    }
    let deadline = Instant::now() + DA_WAIT;
    while da_mounted(&media)? {
        if Instant::now() >= deadline || any_mounted(&media)? {
            return Err(busy());
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    dkioc_eject(&raw)
}

/// Detaches the attached disk image `dev_node`: [`eject_disk`] first; when it
/// fails while no media of the disk is mounted (`diskarbitrationd` slower
/// than 2 s, or the raw device held open), `hdiutil detach` asks
/// `diskarbitrationd` itself to eject it, under `limit`. `force` adds
/// `-force` and is only for an explicit forced teardown. A disk with a
/// mounted volume is never detached: [`eject_disk`]'s `EBUSY` returns. A
/// device already gone is detached.
pub fn detach_disk(dev_node: &str, force: bool, limit: Duration) -> io::Result<()> {
    let refused = match eject_disk(dev_node) {
        Ok(()) => return Ok(()),
        Err(error) if gone(&error) => return Ok(()),
        Err(error) => error,
    };
    let raw = raw_disk_path(dev_node)?;
    if any_mounted(&media_within(raw.trim_start_matches("/dev/r"))?)? {
        return Err(refused);
    }
    let mut args = vec!["detach"];
    if force {
        args.push("-force");
    }
    args.push(dev_node);
    let (code, text) = run_within(HDIUTIL, &args, limit)?;
    let lower = text.to_ascii_lowercase();
    match code {
        Some(0) => Ok(()),
        _ if ["no such file", "not mounted", "couldn't find"]
            .iter()
            .any(|gone| lower.contains(gone)) =>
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

fn gone(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ENXIO))
}

fn busy() -> io::Error {
    io::Error::from_raw_os_error(libc::EBUSY)
}

/// Whether the kernel mount table mounts any of the media `names`.
fn any_mounted(names: &[String]) -> io::Result<bool> {
    Ok(mount_table_fast()?.lines().any(|line| {
        line.split_once(" on ")
            .and_then(|(from, _)| from.strip_prefix("/dev/"))
            .is_some_and(|from| names.iter().any(|name| name == from))
    }))
}

/// Spawns a bounded reader thread that drains `pipe` to EOF while keeping at
/// most [`MAX_PIPE_CAPTURE`] bytes, preventing pipe-buffer fill deadlocks.
fn spawn_pipe_drain<R: Read + Send + 'static>(mut pipe: R) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::sync_channel(1);
    let _ = thread::Builder::new()
        .name("layerfs-pipe-drain".into())
        .spawn(move || {
            let mut kept = Vec::new();
            let mut scratch = [0u8; 8192];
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
/// stderr so pipe buffers never deadlock the child; past `limit` the child is
/// killed and reaped. Returns `(exit_code, stdout, stderr)`.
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
    let out = out_rx
        .and_then(|rx| rx.recv_timeout(PIPE_COLLECT_WAIT).ok())
        .unwrap_or_default();
    let err = err_rx
        .and_then(|rx| rx.recv_timeout(PIPE_COLLECT_WAIT).ok())
        .unwrap_or_default();
    Ok((status.code(), out, err))
}

/// Runs `program` once and waits up to `limit`: its exit code and what it
/// printed (stderr, else stdout); past `limit` it is killed and reaped.
fn run_within(program: &str, args: &[&str], limit: Duration) -> io::Result<(Option<i32>, String)> {
    let (code, out, err) = run_command_bounded(program, args, limit)?;
    Ok((code, if err.trim().is_empty() { out } else { err }))
}
