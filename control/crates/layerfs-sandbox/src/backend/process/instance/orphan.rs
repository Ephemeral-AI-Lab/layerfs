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
use std::fs;
use std::io;
use std::path::Path;

/// The file in a process daemon's folder naming the process its start
/// spawned: `<pid> <start> <boot as 32 hex digits>`, 0600.
pub(crate) const PROCESS: &str = "daemon.process";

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
    if found.len() > 1 {
        return Err(RuntimeError::Protocol(
            "multiple unrecorded daemon processes name one setup; none was signalled or deleted",
        ));
    }
    let found = if found.is_empty() {
        vec![None]
    } else {
        found.into_iter().map(Some).collect()
    };
    for process in found {
        let mut discovered = super::handle::Sandbox::unstarted(
            crate::ContainerId::random()?,
            paths.directory.clone(),
            Vec::new(),
        );
        discovered.process = process;
        crate::lifecycle::destroy::destroy(
            crate::lifecycle::destroy::Target::Unrecorded {
                daemon: Box::new(crate::Daemon::Process(discovered)),
            },
            crate::lifecycle::destroy::Runtime::Stop(5),
            &[],
        )
        .map_err(|error| RuntimeError::Io(io::Error::other(error.message)))?;
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(tag: &str) -> LocalPaths {
        let directory = std::env::temp_dir().join(format!(
            "layerfs-empty-orphan-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        LocalPaths::at(directory)
    }

    #[test]
    fn an_orphan_folder_with_no_process_is_removed() {
        let paths = paths("empty");
        reclaim(&paths).unwrap();
        assert!(!paths.directory.exists());
    }

    #[test]
    fn unknown_workspace_overlay_keeps_the_orphan_folder() {
        let paths = paths("unknown");
        fs::create_dir(paths.overlay.parent().unwrap()).unwrap();
        fs::write(paths.overlay.with_file_name("7.sqlite"), b"workspace").unwrap();
        assert!(reclaim(&paths).is_err());
        assert!(paths.directory.exists());
        fs::remove_dir_all(&paths.directory).unwrap();
    }

    #[test]
    fn missing_overlay_does_not_signal_a_live_daemon() {
        let paths = paths("live-no-overlay");
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let process = LocalProcess::observe(child.id()).unwrap();
        note(&paths.directory, &process).unwrap();
        assert!(!paths.overlay.parent().unwrap().exists());
        assert!(reclaim(&paths).is_err());
        assert!(child.try_wait().unwrap().is_none());
        assert!(paths.directory.exists());
        child.kill().unwrap();
        child.wait().unwrap();
        fs::remove_dir_all(&paths.directory).unwrap();
    }

    #[test]
    fn unknown_workspace_overlay_does_not_signal_a_live_daemon() {
        let paths = paths("live-unknown");
        fs::create_dir(paths.overlay.parent().unwrap()).unwrap();
        fs::write(paths.overlay.with_file_name("7.sqlite"), b"workspace").unwrap();
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let process = LocalProcess::observe(child.id()).unwrap();
        note(&paths.directory, &process).unwrap();
        assert!(reclaim(&paths).is_err());
        assert!(child.try_wait().unwrap().is_none());
        assert!(paths.directory.exists());
        child.kill().unwrap();
        child.wait().unwrap();
        fs::remove_dir_all(&paths.directory).unwrap();
    }
}
