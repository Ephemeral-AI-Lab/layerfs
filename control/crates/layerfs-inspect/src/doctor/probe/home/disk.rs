//! `home.disk` (moved from `home/capacity.rs`, D10): free space on the
//! disk that holds the home, measured by one bounded `df` and judged by the
//! one room rule ([`crate::doctor::probe::machine::disk::room`]).
use super::super::machine::disk::room;
use crate::doctor::probe::Probe;
use crate::doctor::verdict::{Reason, Verdict};
use layerfs_protocol::sdk::SdkValue;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The check code.
pub const DISK: &str = "home.disk";

/// The longest `df` may take.
const DF: Duration = Duration::from_secs(5);

/// The home's disk: its warning when nearly full, `not_checked` when `df`
/// gave no measurement in time, None when there is room. A home that is
/// not there has no disk of its own: None.
pub(super) fn check(home: &Path, probe: &Probe<'_>) -> Option<Verdict> {
    if !home.exists() {
        return None;
    }
    let wait = probe.limit(DF);
    if wait.is_zero() {
        return Some(Verdict::unchecked(Reason::Timeout, Some(DISK)));
    }
    let measured = match measure(home, wait) {
        Ok(measured) => measured,
        Err(reason) => return Some(Verdict::unchecked(reason, Some(DISK))),
    };
    let (filesystem, free) = measured;
    let evidence = vec![
        ("filesystem", SdkValue::text(filesystem)),
        ("path", SdkValue::text(home.display().to_string())),
    ];
    room(DISK, "the disk that holds the home", free, evidence)
}

/// One `df -Pk` of `path` within `wait`: its file system and free bytes.
/// `Err`: `timeout` when it did not answer in time (it is killed and
/// reaped), `lost` when it gave no measurement.
fn measure(path: &Path, wait: Duration) -> Result<(String, u64), Reason> {
    let started = Instant::now();
    let child = Command::new("/bin/df")
        .args(["-Pk"])
        .arg(path)
        .env("LC_ALL", "C")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let mut child = child.map_err(|_| Reason::Lost)?;
    // a readiness wait on the one `df`, never a second one
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() < wait => std::thread::sleep(Duration::from_millis(5)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Reason::Timeout);
            }
        }
    }
    let output = child.wait_with_output().map_err(|_| Reason::Lost)?;
    if !output.status.success() {
        return Err(Reason::Lost);
    }
    let text = std::str::from_utf8(&output.stdout).map_err(|_| Reason::Lost)?;
    let line = text.lines().nth(1).ok_or(Reason::Lost)?;
    let fields: Vec<_> = line.split_whitespace().collect();
    let available = fields.get(3).and_then(|kib| kib.parse::<u64>().ok());
    let bytes = available.and_then(|kib| kib.checked_mul(1024));
    match (fields.first(), bytes) {
        (Some(filesystem), Some(bytes)) => Ok((filesystem.to_string(), bytes)),
        _ => Err(Reason::Lost),
    }
}
