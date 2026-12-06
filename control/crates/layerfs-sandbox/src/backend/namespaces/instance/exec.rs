//! One ordinary command in a namespace Sandbox: the helper enters the
//! Sandbox's mount, PID and IPC namespaces, becomes uid:gid with no
//! capabilities and no-new-privs, and runs the command there. The streams are
//! the helper's own pipes; nothing of this process's environment reaches it.
//! Its environment is its image's, then the search path and the request's
//! (`linux::environment`), which the helper composes from the file the
//! Sandbox's create wrote; a Sandbox an earlier build made has no such
//! file, and its command starts from the search path and the request's
//! alone. Its standard input is the request's bytes, fed non-blockingly while
//! the root runs and closed on root exit, or `/dev/null` with none.
use super::{cgroup, handle::Sandbox};
use crate::runtime::stop::{self, ExecSlot, Stop};
use crate::runtime::trace;
use crate::spawn::search_path::search_path;
use crate::spawn::streams;
use crate::ExecExit;
use crate::{ExecRequest, RuntimeError, WireFailure};
use std::{
    io::{self, Read, Write},
    os::fd::OwnedFd,
    os::unix::net::UnixStream,
    os::unix::process::{CommandExt, ExitStatusExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

/// Why a command cannot run in a namespaces Sandbox whose folder has no
/// helper copy of its own (`bin/layerfs-sandbox-helper`): an earlier build
/// made it, and this one runs no other helper in its place. The caller
/// names the records-only `sandbox remove` as the fix.
pub const NO_HELPER_COPY: &str = "this namespaces Sandbox has no helper copy in its own folder \
     (an earlier build made it), and this build runs no other helper in its place";

impl Sandbox {
    /// [`Sandbox::run_in`] with no exec id: the command joins the Sandbox's
    /// own group.
    pub fn run(
        &self,
        request: &ExecRequest,
        stdout: &mut (dyn Write + Send),
        stderr: &mut (dyn Write + Send),
    ) -> Result<ExecExit, Box<WireFailure>> {
        self.run_in(request, None, stdout, stderr)
    }

    /// Runs `request` once while this Sandbox's init stage runs, as its
    /// uid:gid, in its directory inside the Sandbox, its stdout and stderr
    /// streamed to the sinks while the root runs and for at most
    /// [`crate::spawn::POST_EXIT_DRAIN`] after the root exits (closing open
    /// pipes with `output_held: true` at the limit). A sink failure closes
    /// the command's pipes, still waits for the root exit, and returns the
    /// sink's error. With a `slot`, the command runs in a group
    /// of its own (`ws-<workspace>/exec-<exec>`, its stop handle), which the
    /// helper never joins: a cancel ends only the command, and the helper
    /// reports how it ended. The slot is told the stop handle only once the
    /// command is in its group (the helper says so on a socket); a slot
    /// that refuses it (a cancel came first) has the command ended at once.
    /// The thread that waits for the helper is admitted before the helper
    /// starts: one the OS refuses is the error, with nothing launched.
    pub fn run_in(
        &self,
        request: &ExecRequest,
        slot: Option<ExecSlot<'_>>,
        stdout: &mut (dyn Write + Send),
        stderr: &mut (dyn Write + Send),
    ) -> Result<ExecExit, Box<WireFailure>> {
        check(request).map_err(|cause| self.failure(cause))?;
        let init = self
            .init
            .ok_or_else(|| self.invalid("running command admission"))?;
        self.live()?;
        trace::mark("exec.endpoint");
        let group = match &slot {
            Some(slot) => Some(self.exec_group(slot)?),
            None => None,
        };
        trace::mark("exec.cgroup_create");
        let told = group.as_deref().zip(slot);
        let outcome = self.spawn_in(request, init.pid, told, stdout, stderr);
        if let Some(group) = &group {
            cgroup::remove_exec(group);
        }
        trace::mark("exec.cgroup_remove");
        outcome
    }

    /// The stop handle of command `exec` of Workspace `workspace`: its
    /// group follows from this Sandbox's and the two ids, so whoever holds
    /// the command keeps no table of them.
    pub fn exec_stop(&self, workspace: &str, exec: &str) -> Option<Stop> {
        (stop::component(workspace) && stop::component(exec)).then(|| Stop::Cgroup {
            path: cgroup::exec_path(&self.cgroup, workspace, exec),
        })
    }

    /// The group of the command `slot` names, made new. The slot is told
    /// it only once the command is in it ([`Sandbox::spawn_in`]).
    fn exec_group(&self, slot: &ExecSlot<'_>) -> Result<PathBuf, Box<WireFailure>> {
        if !stop::component(slot.workspace) || !stop::component(slot.exec) {
            return Err(self.failure(RuntimeError::Protocol("exec group names")));
        }
        let group = cgroup::exec_path(&self.cgroup, slot.workspace, slot.exec);
        cgroup::create_exec(&group).map_err(|error| self.io(error))?;
        Ok(group)
    }

    /// Spawns the helper for `request` and waits for it; with `group`, the
    /// command's own group and the slot to tell once the command is in it.
    /// While this thread's steps are timed, the helper writes its stages'
    /// times to a file of its own (`--trace`, [`trace::helper_file`]).
    fn spawn_in(
        &self,
        request: &ExecRequest,
        init: u32,
        group: Option<(&Path, ExecSlot<'_>)>,
        stdout: &mut (dyn Write + Send),
        stderr: &mut (dyn Write + Send),
    ) -> Result<ExecExit, Box<WireFailure>> {
        // a reopened Sandbox runs the helper copy in its own folder; one
        // made before that copy existed has none, and nothing else is used
        // in its place
        match std::fs::metadata(&self.helper) {
            Ok(metadata) if metadata.is_file() && metadata.len() > 0 => {}
            _ => {
                return Err(WireFailure::local(RuntimeError::Unsupported(
                    NO_HELPER_COPY,
                )))
            }
        }
        let mut command = Command::new(&self.helper);
        command
            .arg("exec")
            .arg("--init")
            .arg(init.to_string())
            .arg("--cgroup")
            .arg(cgroup::leaf(&self.cgroup));
        // the helper's stdin is one end of a socket: it writes one byte
        // there once the command is in its group, and its exit closes it
        // (and, with `--stdin inherit`, the command's standard input: the
        // request's bytes are written on this end once it runs)
        let mut ready = None;
        if let Some((path, _)) = &group {
            let (ours, theirs) = UnixStream::pair().map_err(|error| self.io(error))?;
            command
                .arg("--command-cgroup")
                .arg(path)
                .stdin(Stdio::from(OwnedFd::from(theirs)));
            ready = Some(ours);
        } else if request.stdin.is_some() {
            command.stdin(Stdio::piped());
        } else {
            command.stdin(Stdio::null());
        }
        if request.stdin.is_some() {
            command.arg("--stdin").arg("inherit");
        }
        // a Sandbox started with the bundle's runtime layer (R5): its `bin`
        // ends the command's PATH, so an image with no `bash` still runs one
        if self.paths.runtime.is_dir() {
            command
                .arg("--runtime")
                .arg(crate::backend::namespaces::linux::runtime::GUEST);
        }
        // the image's environment, which the helper reads and sets on the
        // command alone, so none of it reaches the helper's own process
        let composed = match std::fs::symlink_metadata(&self.paths.image_environment) {
            Ok(metadata) if metadata.is_file() => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Ok(_) => return Err(self.invalid("the Sandbox's image environment is not a file")),
            Err(error) => return Err(self.io(error)),
        };
        if composed {
            command
                .arg("--image-env")
                .arg(&self.paths.image_environment);
        }
        command
            .arg("--uid")
            .arg(request.identity.uid.to_string())
            .arg("--gid")
            .arg(request.identity.gid.to_string())
            .arg("--cwd")
            .arg(&request.directory)
            .env_clear()
            .current_dir(self.directory())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        // with the image's environment the helper sets the search path
        // first; without it the command inherits this one
        if !composed {
            command.env("PATH", search_path());
        }
        for entry in &request.environment {
            if let Some((name, value)) = entry.split_once('=') {
                command.env(name, value);
            }
        }
        // the waiter is admitted before the helper starts: a thread the OS
        // refuses launches neither helper nor command
        let waiter = streams::Waiter::admit().map_err(|error| self.io(error))?;
        let traced = trace::helper_file();
        if let Some(file) = &traced {
            command.arg("--trace").arg(file);
        }
        command.arg("--").args(&request.arguments);
        let spawned = traced.is_some().then(std::time::SystemTime::now);
        let child = command.spawn();
        trace::mark("exec.helper_spawn");
        let mut child = child.map_err(|error| {
            if let Some(file) = &traced {
                let _ = std::fs::remove_file(file);
            }
            let mut failure = self.io(error);
            failure.attempted = true;
            failure
        })?;
        let pid = child.id();
        // this process's copy of the helper's end goes, so the helper's
        // exit is an end of file here
        drop(command);
        let (refused, input, group) = match (ready, group) {
            (Some(mut ready), Some((path, slot))) => {
                let (refused, started) = told(&mut ready, path, slot);
                (
                    refused,
                    started.then_some(streams::Input::Socket(ready)),
                    Some(path),
                )
            }
            _ => (None, child.stdin.take().map(streams::Input::Pipe), None),
        };
        let driven = match waiter.prepare(&input, &mut child) {
            Ok(()) => waiter
                .drive(child, input, request.stdin.as_deref(), stdout, stderr)
                .map_err(|error| {
                    let mut failure = self.io(error);
                    failure.attempted = true;
                    failure
                }),
            Err(error) => Err(self.aborted(child, group, error)),
        };
        trace::mark("exec.helper_wait");
        if let (Some(file), Some(spawned)) = (&traced, spawned) {
            trace::helper(file, spawned);
        }
        let driven = driven?;
        let status = driven.status;
        if let Some(error) = refused {
            let mut failure = self.io(error);
            failure.attempted = true;
            return Err(failure);
        }
        let code = (status.code())
            .or_else(|| status.signal().map(|signal| 128 + signal))
            .ok_or_else(|| self.invalid("namespaces command exit status"))?;
        if status.code().is_none() {
            // the helper ends itself with a signal when it cannot set the
            // command up (or the Sandbox ended under it), so this is a
            // reported failure, never a command's exit code
            return Err(self.invalid("namespaces exec: the helper ended without a status"));
        }
        Ok(ExecExit {
            code,
            pid: Some(pid),
            stdout_bytes: driven.stdout_bytes,
            stderr_bytes: driven.stderr_bytes,
            output_held: driven.output_held,
        })
    }

    /// A helper this backend cannot drive once it started: its command's
    /// group is killed first, so what the command started ends with it, then
    /// the helper is reaped. The command was attempted.
    fn aborted(
        &self,
        mut child: Child,
        group: Option<&Path>,
        error: io::Error,
    ) -> Box<WireFailure> {
        if let Some(path) = group {
            let _ = stop::kill(&Stop::Cgroup {
                path: path.to_path_buf(),
            });
        }
        let _ = child.kill();
        let _ = child.wait();
        let mut failure = self.io(error);
        failure.attempted = true;
        failure
    }
}

/// Waits for the helper to say the command is in its group `path` (one
/// byte on `ready`), then tells `slot` its stop handle; with it, whether
/// the command started. Bounded by the helper: its exit ends the wait,
/// with nothing told (the command did not start). A slot that refuses it
/// as interrupted (a cancel came first) has the command ended at once with
/// the kill and runs on to its exit, which then reports the signal; any
/// other refusal ends it too and is the error returned.
fn told(ready: &mut UnixStream, path: &Path, slot: ExecSlot<'_>) -> (Option<io::Error>, bool) {
    let mut byte = [0u8; 1];
    if !matches!(ready.read(&mut byte), Ok(1)) {
        return (None, false);
    }
    let handle = Stop::Cgroup {
        path: path.to_path_buf(),
    };
    let Err(error) = (slot.spawned)(&handle) else {
        return (None, true);
    };
    // the cancel was answered as SIGKILL: no SIGTERM first, which a
    // default disposition makes fatal at once and reports as 143
    let _ = stop::kill(&handle);
    (
        (error.kind() != io::ErrorKind::Interrupted).then_some(error),
        true,
    )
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
