//! A process daemon's folder that no record names (macOS Sandboxes, the
//! host environment on both systems): what a start killed between its
//! spawn and the save of its record leaves. The next start of that Store
//! finds the folder, stops the daemon it may still hold, removes it and
//! goes on, as the namespaces backend does (`namespaces/instance/daemon.rs`
//! `reclaim_unrecorded`).
//!
//! The daemon is found by its identity, never by a pid alone: the start
//! writes [`PROCESS`] (`<pid> <start> <boot>`) right after the spawn, and a
//! folder from before that write is matched by a process of this user
//! whose arguments are exactly those its start gave it: `--config <this
//! folder's setup>` as its last two (Linux: then `--new-session`, the one
//! argument the daemon takes after them; `/proc` on Linux, `ps` on macOS).
//! Each candidate is observed first (`LocalProcess::observe`), its command
//! line is read after that, and it counts only while that observed process
//! still runs, so a pid reused in between is never taken, and only the
//! observed identity is signalled. A daemon that survives KILL keeps its
//! folder and refuses the start.
use crate::spawn::LocalPaths;
use crate::RuntimeError;
use layerfs_os::process::LocalProcess;
use nix::sys::signal::Signal;
use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

/// The file in a process daemon's folder naming the process its start
/// spawned: `<pid> <start> <boot as 32 hex digits>`, 0600.
pub(crate) const PROCESS: &str = "daemon.process";

/// How long a stopped daemon may take to end after TERM, then after KILL.
const TERM_WAIT: Duration = Duration::from_secs(5);
const KILL_WAIT: Duration = Duration::from_secs(2);
const PAUSE: Duration = Duration::from_millis(20);

/// Writes [`PROCESS`] for `process` in `directory`, once.
pub(crate) fn note(directory: &Path, process: &LocalProcess) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let boot = process
        .boot
        .map(|boot| format!("{boot:032x}"))
        .unwrap_or_default();
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(directory.join(PROCESS))?
        .write_all(format!("{} {} {boot}\n", process.pid, process.start).as_bytes())
}

/// The process [`PROCESS`] in `directory` names, if it is readable.
pub(crate) fn noted(directory: &Path) -> Option<LocalProcess> {
    let text = fs::read_to_string(directory.join(PROCESS)).ok()?;
    let mut words = text.split_whitespace();
    let pid = words.next()?.parse().ok()?;
    let start = words.next()?.parse().ok()?;
    let boot = u128::from_str_radix(words.next()?, 16).ok()?;
    Some(LocalProcess {
        pid,
        start,
        boot: Some(boot),
    })
}

/// Stops the daemon unrecorded folder `paths` may still hold, with its
/// process group as a local Stop does, and removes the folder.
pub(crate) fn reclaim(paths: &LocalPaths) -> Result<(), RuntimeError> {
    let found = match noted(&paths.directory) {
        Some(process) => vec![process],
        None => by_command_line(&paths.config)?,
    };
    for process in found {
        for (signal, wait) in [(Signal::SIGTERM, TERM_WAIT), (Signal::SIGKILL, KILL_WAIT)] {
            if !process.alive() {
                break;
            }
            match nix::sys::signal::killpg(layerfs_os::process::pid(process.pid)?, signal) {
                Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
                Err(errno) => return Err(io::Error::from(errno).into()),
            }
            let deadline = Instant::now() + wait;
            while process.alive() && Instant::now() < deadline {
                std::thread::sleep(PAUSE);
            }
        }
        if process.alive() {
            return Err(RuntimeError::Protocol(
                "an unrecorded daemon of this Store still runs after KILL; its folder stays",
            ));
        }
        super::groups::end(&paths.directory, Some(process), KILL_WAIT)?;
    }
    match fs::remove_dir_all(&paths.directory) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

/// The processes of this user whose arguments are exactly a process
/// daemon's: `--config <config>`, then `--new-session` (its start's) or
/// nothing. Each is observed before its command line is read and kept only
/// while that observed process still runs.
#[cfg(target_os = "linux")]
fn by_command_line(config: &Path) -> Result<Vec<LocalProcess>, RuntimeError> {
    use std::os::unix::fs::MetadataExt;
    let me = nix::unistd::geteuid().as_raw();
    let config = config.as_os_str().as_encoded_bytes();
    let mut found = Vec::new();
    for (pid, _) in layerfs_os::process::processes()? {
        let Ok(process) = LocalProcess::observe(pid) else {
            continue;
        };
        let folder = format!("/proc/{pid}");
        if fs::metadata(&folder).ok().map(|m| m.uid()) != Some(me) {
            continue;
        }
        let line = fs::read(format!("{folder}/cmdline")).unwrap_or_default();
        let args: Vec<&[u8]> = line.split(|b| *b == 0).filter(|a| !a.is_empty()).collect();
        // the command line read is the observed process's while it runs
        if daemon_arguments(&args, config) && process.alive() {
            found.push(process);
        }
    }
    Ok(found)
}

/// Whether `args` (the program first) are exactly a process daemon's:
/// `<program> --config <config>`, with `--new-session` after them or not.
#[cfg(target_os = "linux")]
fn daemon_arguments(args: &[&[u8]], config: &[u8]) -> bool {
    let named =
        |rest: &[&[u8]]| matches!(rest, [flag, path] if *flag == b"--config" && *path == config);
    match args {
        [_, rest @ ..] if named(rest) => true,
        [_, rest @ .., last] if *last == crate::spawn::NEW_SESSION.as_bytes() => named(rest),
        _ => false,
    }
}

/// The processes of this user whose command line ends `--config <config>`,
/// from `ps` (macOS has no `/proc`; its process daemon takes no argument
/// after them). A candidate of the listing is observed, then its command
/// line is listed again and checked, and it is kept only while that
/// observed process still runs. A `ps` that cannot run refuses the start:
/// without it no daemon can be ruled out.
#[cfg(target_os = "macos")]
fn by_command_line(config: &Path) -> Result<Vec<LocalProcess>, RuntimeError> {
    let me = nix::unistd::geteuid().as_raw().to_string();
    let suffix = format!(" --config {}", config.display());
    let listed = ps(&["-axww", "-o", "pid=,uid=,command="])?;
    let ours = |uid: &str, command: &str| uid == me && command.trim_end().ends_with(&suffix);
    let candidates: Vec<u32> = (listed.lines())
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let pid: u32 = words.next()?.parse().ok()?;
            ours(words.next()?, line).then_some(pid)
        })
        .collect();
    let mut found = Vec::new();
    for pid in candidates {
        let Ok(process) = LocalProcess::observe(pid) else {
            continue;
        };
        let again = ps(&["-ww", "-o", "uid=,command=", "-p", &pid.to_string()])?;
        let mut line = again
            .lines()
            .next()
            .unwrap_or("")
            .trim_start()
            .splitn(2, ' ');
        let (uid, command) = (line.next().unwrap_or(""), line.next().unwrap_or(""));
        if ours(uid, &format!(" {command}")) && process.alive() {
            found.push(process);
        }
    }
    Ok(found)
}

/// What `/bin/ps` with `args` prints; a `ps` that fails refuses, except
/// for one that names a single process that is gone (an empty listing).
#[cfg(target_os = "macos")]
fn ps(args: &[&str]) -> Result<String, RuntimeError> {
    let listed = std::process::Command::new("/bin/ps")
        .args(args)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()?;
    let text = String::from_utf8_lossy(&listed.stdout).into_owned();
    match listed.status.success() || (args.contains(&"-p") && text.trim().is_empty()) {
        true => Ok(text),
        false => Err(RuntimeError::Protocol(
            "ps did not list the processes that may hold an unrecorded daemon folder",
        )),
    }
}
