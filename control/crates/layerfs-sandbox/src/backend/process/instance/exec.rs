//! One ordinary command to its end in a local Sandbox: the command identity,
//! the Workspace directory, a search path (on macOS this process's own), and
//! (on macOS) the caller's Rust and Git locations (`RUSTUP_HOME`,
//! `CARGO_HOME`, `GIT_CONFIG_GLOBAL`) when present; nothing else of this
//! process's environment, no shell of its own and no implicit timeout. Each
//! command leads a process group of its own, named in the Sandbox until it is
//! empty, so what it leaves running ends with the Sandbox.
use super::handle::Sandbox;
use crate::backend::process::instance::groups;
use crate::runtime::stop::{ExecSlot, Stop};
use crate::spawn::search_path::host_search_path;
use crate::spawn::streams;
use crate::{ExecExit, ExecRequest, WireFailure};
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
    /// command's stop handle, its process group and leader, while its
    /// process is [`held`], and only then does it become the command; a slot
    /// that fails ends the group at once. One that refuses it as interrupted
    /// (a cancel came first) lets the process run on to that end, which its
    /// exit code then reports. The thread that
    /// waits for the command is admitted before the command starts: one the
    /// OS refuses is the error, with nothing launched.
    pub fn run_in(
        &self,
        request: &ExecRequest,
        mut slot: Option<ExecSlot<'_>>,
        stdout: &mut (dyn Write + Send),
        stderr: &mut (dyn Write + Send),
    ) -> Result<ExecExit, Box<WireFailure>> {
        request.check().map_err(|cause| self.failure(cause))?;
        self.live()?;
        let mut command = match &slot {
            Some(_) => held(request),
            None => {
                let mut command = Command::new(&request.arguments[0]);
                command.args(&request.arguments[1..]);
                command
            }
        };
        command.env_clear();
        if !layerfs_store::admin::open::host::is_host_worker() {
            command
                .env("PATH", host_search_path())
                .envs(user_environment());
        }
        command
            .current_dir(Path::new(&request.directory))
            // std drops supplementary groups (setgroups 0) when it sets a uid as root
            .uid(request.identity.uid)
            .gid(request.identity.gid)
            .process_group(0)
            .stdin(match request.stdin.is_some() || slot.is_some() {
                true => Stdio::piped(),
                false => Stdio::null(),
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
        // named before it is released: the leader is not reaped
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
            (Ok(leader), Ok(())) => {
                if let (Some(_), Some(stdin)) = (&slot, &mut child.stdin) {
                    // the line `held` waits for; one that ended meanwhile
                    // does not read it: its exit says so
                    let _ = stdin.write_all(b"\n");
                }
                leader
            }
            // a cancel came before the handle was told: the process ends
            // here, by the kill or with its input, and its exit reports it
            (Ok(leader), Err(error)) if error.kind() == io::ErrorKind::Interrupted => {
                if let Ok(group) = process::pid(pid) {
                    let _ = killpg(group, Signal::SIGKILL);
                }
                child.stdin = None;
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
        let code = (driven.status)
            .and_then(|status| {
                (status.code()).or_else(|| status.signal().map(|signal| 128 + signal))
            })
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

/// `request` held in a `bash` until its caller has recorded how to stop it
/// and writes a line: the same process then becomes the command. A caller
/// that is gone before that ends its input, and the command never runs. The
/// command of a Workspace is a `bash` too, so one that is missing is the same
/// error. `-p` takes no function, option or start file from the environment,
/// where a function named `read` would let the command run at once, and
/// `--norc` not the `.bashrc` that bash runs when `SSH_CLIENT` is set; the two
/// lists of options `-p` would not pass on go through `env`.
fn held(request: &ExecRequest) -> Command {
    let input = match request.stdin {
        Some(_) => "",
        None => " </dev/null",
    };
    let mut command = Command::new("bash");
    command.args(["--norc", "-p", "-c"]);
    command.arg(format!(r#"TMOUT=0 read -r _ && exec "$@"{input}"#));
    command.arg("bash");
    let options =
        |entry: &&String| entry.starts_with("SHELLOPTS=") || entry.starts_with("BASHOPTS=");
    let options: Vec<_> = request.environment.iter().filter(options).collect();
    if !options.is_empty() {
        command.arg("/usr/bin/env").args(options);
    }
    command.args(&request.arguments);
    command
}

/// The caller's Rust and Git locations, when present, so a command
/// whose `HOME` is the Sandbox's scratch directory still sees them unless the
/// caller's environment or the request sets its own.
pub(crate) fn user_environment() -> Vec<(&'static str, OsString)> {
    use std::path::PathBuf;
    let home = non_empty_env("HOME").map(PathBuf::from);
    let existing = |path: PathBuf| path.exists().then(|| path.into_os_string());
    let mut vars = Vec::new();
    for (name, subdir) in [("RUSTUP_HOME", ".rustup"), ("CARGO_HOME", ".cargo")] {
        let value =
            non_empty_env(name).or_else(|| home.as_ref().and_then(|h| existing(h.join(subdir))));
        if let Some(value) = value {
            vars.push((name, value));
        }
    }
    let git_config = non_empty_env("GIT_CONFIG_GLOBAL")
        .or_else(|| home.as_ref().and_then(|h| existing(h.join(".gitconfig"))))
        .or_else(|| {
            let xdg = non_empty_env("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .or_else(|| home.as_ref().map(|h| h.join(".config")))?;
            existing(xdg.join("git").join("config"))
        });
    if let Some(value) = git_config {
        vars.push(("GIT_CONFIG_GLOBAL", value));
    }
    vars
}

fn non_empty_env(name: &str) -> Option<OsString> {
    std::env::var_os(name).filter(|value| !value.is_empty())
}
