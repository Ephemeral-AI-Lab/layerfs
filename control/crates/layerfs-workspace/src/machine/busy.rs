//! Low-cost mount-holder lookup when a Workspace unmount is refused `Busy`
//! (`unmount:kernel`).

use layerfs_home::reply::outcome::with_next;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};

#[cfg(target_os = "macos")]
const LSOF: &str = "/usr/sbin/lsof";
#[cfg(target_os = "macos")]
const LSOF_WAIT: std::time::Duration = std::time::Duration::from_millis(500);
#[cfg(target_os = "macos")]
const LSOF_LIMIT: u64 = 16 * 1024;
#[cfg(target_os = "macos")]
const MAX_HOLDERS: usize = 8;

/// Attaches the mount `path` (and, when cheaply available on macOS, the
/// processes holding it) to a `Busy` `unmount:kernel` refusal.
pub(crate) fn attach_holders(path: &str, refusal: SdkRefusal) -> SdkRefusal {
    let refusal = with_next(refusal, "path", SdkValue::text(path));
    #[cfg(target_os = "macos")]
    {
        let holders = holding_processes(path);
        if !holders.is_empty() {
            let list = holders.into_iter().map(SdkValue::text).collect();
            return with_next(refusal, "holders", SdkValue::List(list));
        }
    }
    refusal
}

#[cfg(target_os = "macos")]
fn holding_processes(path: &str) -> Vec<String> {
    use std::io::Read as _;
    use std::process::{Command, Stdio};

    let mount = std::path::Path::new(path);
    if !mount.exists() || !std::path::Path::new(LSOF).is_file() {
        return Vec::new();
    }
    let target = std::fs::canonicalize(mount).unwrap_or_else(|_| mount.to_path_buf());
    let Ok(mut child) = Command::new(LSOF)
        .args(["-F", "pc", "-w", "-n", "-P", "-S", "2", "+f", "--"])
        .arg(&target)
        .env_clear()
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
    else {
        return Vec::new();
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Vec::new();
    };
    let Ok(reader) = std::thread::Builder::new()
        .name("layerfs-busy-lsof".into())
        .spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout.take(LSOF_LIMIT).read_to_end(&mut buf);
            buf
        })
    else {
        let _ = child.kill();
        let _ = child.wait();
        return Vec::new();
    };
    let deadline = std::time::Instant::now() + LSOF_WAIT;
    let finished = loop {
        match child.try_wait() {
            Ok(Some(_)) => break true,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
        }
    };
    let output = reader.join().unwrap_or_default();
    if !finished {
        return Vec::new();
    }
    parse_lsof_holders(&output, std::process::id())
}

#[cfg(target_os = "macos")]
fn parse_lsof_holders(output: &[u8], self_pid: u32) -> Vec<String> {
    let text = String::from_utf8_lossy(output);
    let mut holders = Vec::new();
    let mut seen = Vec::new();
    let mut pid: Option<u32> = None;
    let mut cmd: Option<String> = None;
    let flush =
        |pid: Option<u32>, cmd: Option<String>, seen: &mut Vec<u32>, holders: &mut Vec<String>| {
            let Some(pid) = pid else { return };
            if pid == self_pid || seen.contains(&pid) || holders.len() >= MAX_HOLDERS {
                return;
            }
            seen.push(pid);
            let label = match cmd {
                Some(name) if !name.is_empty() => format!("{name} (pid {pid})"),
                _ => format!("pid {pid}"),
            };
            holders.push(label);
        };
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix('p') {
            flush(pid.take(), cmd.take(), &mut seen, &mut holders);
            if holders.len() >= MAX_HOLDERS {
                break;
            }
            pid = rest.parse::<u32>().ok();
        } else if let Some(rest) = line.strip_prefix('c') {
            let clean: String = rest.chars().filter(|c| !c.is_control()).collect();
            cmd = Some(clean);
        }
    }
    flush(pid, cmd, &mut seen, &mut holders);
    holders
}
