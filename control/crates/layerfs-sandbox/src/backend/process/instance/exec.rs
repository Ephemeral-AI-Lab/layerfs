//! One ordinary command to its end in a local Sandbox: the command identity,
//! the Workspace directory, a search path (on macOS this process's own), and
//! the caller's toolchain, Git, npm/pnpm and SSH agent locations (`RUSTUP_HOME`,
//! `CARGO_HOME`, `GIT_CONFIG_GLOBAL`, `npm_config_userconfig`,
//! `npm_config_cache`, `npm_config_store_dir`, `npm_config_cache_dir`,
//! `SSH_AUTH_SOCK`) when present; nothing else of this process's environment,
//! no shell of its own and no implicit timeout. Each command leads a process
//! group of its own, named in the Sandbox until it is empty, so what it leaves
//! running ends with the Sandbox.
use super::handle::Sandbox;
use crate::backend::process::instance::groups;
use crate::runtime::stop::{ExecSlot, Stop};
use crate::spawn::search_path::host_search_path;
use crate::spawn::streams;
use crate::{ExecExit, ExecRequest, RuntimeError, WireFailure};
use layerfs_os::process::{self, LocalProcess};
use nix::sys::signal::{killpg, Signal};
use std::{
    ffi::OsString,
    io::{self, Write},
    os::unix::process::{CommandExt, ExitStatusExt},
    path::Path,
    process::{Child, Command, Stdio},
};

impl Sandbox {
    /// [`Sandbox::run_in`] with no slot to tell its stop handle to.
    pub fn run(
        &self,
        request: &ExecRequest,
        stdout: &mut (dyn Write + Send),
        stderr: &mut (dyn Write + Send),
    ) -> Result<ExecExit, Box<WireFailure>> {
        self.run_in(request, None, stdout, stderr)
    }

    /// Runs `request` once while this Sandbox's daemon runs: as its uid/gid
    /// with no supplementary groups, in its directory, its stdout and stderr
    /// streamed to the sinks while the root runs and for at most
    /// [`crate::spawn::POST_EXIT_DRAIN`] after the root exits (closing open
    /// pipes with `output_held: true` at the limit). A sink failure closes the
    /// command's pipes, still waits for the root exit, and returns the sink's
    /// error. Its standard input is the request's bytes, fed while the root
    /// runs and closed on root exit, or `/dev/null` with none. The exit
    /// code is 128 + the signal for a command a signal ended, as the Engine
    /// reports it; the process id is diagnostic only. A `slot` is told the
    /// command's stop handle, its process group and leader, before its
    /// output is read; a slot that fails ends the group at once. One that
    /// refuses it as interrupted (a cancel came first) lets the command run
    /// on to that end, which its exit code then reports. The thread that
    /// waits for the command is admitted before the command starts: one the
    /// OS refuses is the error, with nothing launched.
    pub fn run_in(
        &self,
        request: &ExecRequest,
        mut slot: Option<ExecSlot<'_>>,
        stdout: &mut (dyn Write + Send),
        stderr: &mut (dyn Write + Send),
    ) -> Result<ExecExit, Box<WireFailure>> {
        check(request).map_err(|cause| self.failure(cause))?;
        self.live()?;
        let mut command = Command::new(&request.arguments[0]);
        command
            .args(&request.arguments[1..])
            .env_clear()
            .env("PATH", host_search_path())
            .envs(user_environment(&request.environment))
            .current_dir(Path::new(&request.directory))
            // std drops supplementary groups (setgroups 0) when it sets a uid as root
            .uid(request.identity.uid)
            .gid(request.identity.gid)
            .process_group(0)
            .stdin(match request.stdin {
                Some(_) => Stdio::piped(),
                None => Stdio::null(),
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for entry in &request.environment {
            if let Some((name, value)) = entry.split_once('=') {
                command.env(name, value);
            }
        }
        // the waiter is admitted before the command starts: a thread the OS
        // refuses launches nothing
        let waiter = streams::Waiter::admit().map_err(|error| self.io(error))?;
        let mut child = command.spawn().map_err(|error| {
            let mut failure = self.io(error);
            failure.attempted = true;
            failure
        })?;
        let pid = child.id();
        // launched: a failure from here ends the group it leads, once; one
        // left unnamed would outlive the Sandbox
        let ended = |mut child: Child, error: io::Error| {
            if let Ok(group) = process::pid(pid) {
                let _ = killpg(group, Signal::SIGKILL);
            }
            let _ = child.wait();
            let mut failure = self.io(error);
            failure.attempted = true;
            failure
        };
        // named before anything is waited for: the leader is not reaped
        // before the wait below, so it is observable even once it exited
        let named = LocalProcess::observe(pid)
            .and_then(|leader| groups::name(self.directory(), leader).map(|()| leader));
        let told = match (&named, slot.as_mut()) {
            (Ok(leader), Some(slot)) => (slot.spawned)(&Stop::Group {
                pgid: pid,
                leader: *leader,
            }),
            _ => Ok(()),
        };
        let leader = match (named, told) {
            (Ok(leader), Ok(())) => leader,
            // a cancel came before the handle was told: the command ends
            // here and runs on to that end, which its exit reports
            (Ok(leader), Err(error)) if error.kind() == io::ErrorKind::Interrupted => {
                if let Ok(group) = process::pid(pid) {
                    let _ = killpg(group, Signal::SIGKILL);
                }
                leader
            }
            (Err(error), _) | (_, Err(error)) => return Err(ended(child, error)),
        };
        let input = child.stdin.take().map(streams::Input::Pipe);
        let driven = match waiter.prepare(&input, &mut child) {
            Ok(()) => waiter
                .drive(child, input, request.stdin.as_deref(), stdout, stderr)
                .map_err(|error| {
                    let mut failure = self.io(error);
                    failure.attempted = true;
                    failure
                }),
            Err(error) => Err(ended(child, error)),
        };
        // a name left behind is harmless: its group is checked again when ended
        let _ = groups::forget_if_empty(self.directory(), leader);
        let driven = driven?;
        let status = driven.status;
        let code = status
            .code()
            .or_else(|| status.signal().map(|signal| 128 + signal))
            .ok_or_else(|| self.invalid("local command exit status"))?;
        Ok(ExecExit {
            code,
            pid: Some(pid),
            stdout_bytes: driven.stdout_bytes,
            stderr_bytes: driven.stderr_bytes,
            output_held: driven.output_held,
        })
    }
}

/// The Engine's own checks of an ordinary command.
fn check(request: &ExecRequest) -> Result<(), RuntimeError> {
    request.identity.check()?;
    if request.arguments.is_empty()
        || request.arguments[0].is_empty()
        || !Path::new(&request.directory).is_absolute()
        || (request.arguments.iter())
            .chain(&request.environment)
            .chain(std::iter::once(&request.directory))
            .any(|v| v.as_bytes().contains(&0))
    {
        return Err(RuntimeError::Protocol("ordinary command fields"));
    }
    if (request.environment.iter()).any(|v| !v.contains('=') || v.starts_with('=')) {
        return Err(RuntimeError::Protocol("ordinary environment field"));
    }
    Ok(())
}

/// The caller's toolchain, Git, npm/pnpm and SSH agent locations, when
/// present, so a command whose `HOME` is the Sandbox's scratch directory still
/// sees them unless the caller's environment or the request sets its own.
fn user_environment(request_environment: &[String]) -> Vec<(&'static str, OsString)> {
    use std::path::PathBuf;
    let home = non_empty_env("HOME").map(PathBuf::from);
    let existing = |path: PathBuf| path.exists().then(|| path.into_os_string());
    let mut vars = Vec::new();
    let mut push = |name: &'static str, value: Option<OsString>| {
        if !request_sets(request_environment, name) {
            if let Some(value) = value {
                vars.push((name, value));
            }
        }
    };
    for (name, subdir) in [("RUSTUP_HOME", ".rustup"), ("CARGO_HOME", ".cargo")] {
        let value =
            non_empty_env(name).or_else(|| home.as_ref().and_then(|h| existing(h.join(subdir))));
        push(name, value);
    }
    let xdg_config = non_empty_env("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|h| h.join(".config")));
    let git_config = non_empty_env("GIT_CONFIG_GLOBAL")
        .or_else(|| home.as_ref().and_then(|h| existing(h.join(".gitconfig"))))
        .or_else(|| {
            xdg_config
                .as_ref()
                .and_then(|xdg| existing(xdg.join("git/config")))
        });
    push("GIT_CONFIG_GLOBAL", git_config);
    push("SSH_AUTH_SOCK", non_empty_env("SSH_AUTH_SOCK"));

    let userconfig = npm_env("npm_config_userconfig", "NPM_CONFIG_USERCONFIG")
        .or_else(|| home.as_ref().and_then(|h| existing(h.join(".npmrc"))));
    let npmrc_store_dir = userconfig
        .as_deref()
        .and_then(|p| rc_store_dir(Path::new(p), home.as_deref()));
    push("npm_config_userconfig", userconfig);

    let npm_cache = npm_env("npm_config_cache", "NPM_CONFIG_CACHE")
        .or_else(|| home.as_ref().and_then(|h| existing(h.join(".npm"))));
    push("npm_config_cache", npm_cache);

    let store_dir = npm_env("npm_config_store_dir", "NPM_CONFIG_STORE_DIR").or_else(|| {
        match npmrc_store_dir {
            // Absolute store-dir in userconfig is already read via npm_config_userconfig.
            Some((_, false)) => None,
            Some((expanded, true)) => Some(expanded),
            None => pnpm_store_dir(home.as_deref(), xdg_config.as_deref()),
        }
    });
    push("npm_config_store_dir", store_dir);

    let cache_dir = npm_env("npm_config_cache_dir", "NPM_CONFIG_CACHE_DIR")
        .or_else(|| home.as_ref().and_then(|h| existing(pnpm_cache_dir(h))));
    push("npm_config_cache_dir", cache_dir);
    vars
}

/// Resolves pnpm's host store directory from pnpm's rc files or the platform default
/// so cross-volume Workspaces do not fall back to `<workspace>/.pnpm-store`.
fn pnpm_store_dir(home: Option<&Path>, xdg_config: Option<&Path>) -> Option<OsString> {
    let mut rc_paths = Vec::new();
    #[cfg(target_os = "macos")]
    if let Some(h) = home {
        rc_paths.push(h.join("Library/Preferences/pnpm/rc"));
    }
    if let Some(xdg) = xdg_config {
        rc_paths.push(xdg.join("pnpm/rc"));
    }
    for path in rc_paths {
        if let Some((dir, _)) = rc_store_dir(&path, home) {
            return Some(dir);
        }
    }
    let h = home.filter(|h| h.is_dir())?;
    #[cfg(target_os = "macos")]
    {
        Some(h.join("Library/pnpm/store").into_os_string())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let data = non_empty_env("XDG_DATA_HOME")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| h.join(".local/share"));
        Some(data.join("pnpm/store").into_os_string())
    }
}

fn pnpm_cache_dir(home: &Path) -> std::path::PathBuf {
    #[cfg(target_os = "macos")]
    {
        home.join("Library/Caches/pnpm")
    }
    #[cfg(not(target_os = "macos"))]
    {
        non_empty_env("XDG_CACHE_HOME")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| home.join(".cache"))
            .join("pnpm")
    }
}

/// Reads `store-dir` from an npm/pnpm ini rc file, expanding a leading `~/`.
fn rc_store_dir(path: &Path, home: Option<&Path>) -> Option<(OsString, bool)> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut found = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(['#', ';']) {
            continue;
        }
        let Some((key, value)) = trimmed.split_once('=') else {
            continue;
        };
        if !matches!(key.trim(), "store-dir" | "store_dir") {
            continue;
        }
        let value = value.trim();
        let unquoted = if (value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\''))
        {
            &value[1..value.len() - 1]
        } else {
            value
        };
        if !unquoted.is_empty() {
            let expanded = match (unquoted.strip_prefix("~/"), home) {
                (Some(rest), Some(h)) => (h.join(rest).into_os_string(), true),
                _ => (OsString::from(unquoted), false),
            };
            found = Some(expanded);
        }
    }
    found
}

fn request_sets(environment: &[String], name: &str) -> bool {
    let fold_case = name.starts_with("npm_config_");
    environment.iter().any(|entry| {
        entry.split_once('=').is_some_and(|(key, _)| {
            if fold_case {
                key.eq_ignore_ascii_case(name)
            } else {
                key == name
            }
        })
    })
}

fn npm_env(lower: &str, upper: &str) -> Option<OsString> {
    non_empty_env(lower).or_else(|| non_empty_env(upper))
}

fn non_empty_env(name: &str) -> Option<OsString> {
    std::env::var_os(name).filter(|value| !value.is_empty())
}
