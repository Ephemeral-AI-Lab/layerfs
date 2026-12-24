//! One ordinary command in a namespace Sandbox: the Sandbox's outer init
//! stage, which holds the mount, PID, IPC and network namespaces commands
//! run in, starts it as a child of its own (`super::start`); the command
//! becomes uid:gid with no capabilities and no-new-privs and runs there. The
//! streams are pipes of this process whose other ends only the command
//! holds; nothing of this process's environment reaches it. Its environment
//! is its image's, then the search path and the request's
//! (`linux::environment`), composed here from the file the Sandbox's create
//! wrote; a Sandbox an earlier build made has no such file, and its command
//! starts from the search path and the request's alone. Its standard input
//! is the request's bytes, fed non-blockingly while the root runs and closed
//! on root exit, or `/dev/null` with none.
use super::{
    cgroup,
    handle::Sandbox,
    start::{Held, Inherited, Program, Start},
};
use crate::backend::namespaces::linux::{environment, runtime};
use crate::runtime::stop::{self, ExecSlot, Stop};
use crate::runtime::trace;
use crate::spawn::search_path::search_path;
use crate::spawn::streams;
use crate::ExecExit;
use crate::{ExecRequest, RuntimeError, WireFailure};
use std::{
    ffi::OsStr,
    io::{self, Read, Write},
    os::fd::AsFd,
    os::unix::fs::OpenOptionsExt,
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
};

/// Why a command cannot run in a namespaces Sandbox whose init stage has no
/// socket for commands: an earlier build made it, and this one starts no
/// command another way. The caller names the records-only `sandbox remove`
/// as the fix.
pub const NO_COMMANDS: &str = "this namespaces Sandbox's init stage takes no commands \
     (an earlier build made it), and this build starts none another way";
/// A command whose end nobody saw: the init stage, the Sandbox's helper,
/// ended before it.
const NO_STATUS: &str = "namespaces exec: the helper ended without a status";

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
    /// sink's error. With a `slot`, the command is created in a group of its
    /// own (`ws-<workspace>/exec-<exec>`, its stop handle), which holds
    /// nothing else: a cancel ends only the command, and the init stage says
    /// how it ended. The slot is told the stop handle only once the command
    /// runs in its group; a slot that refuses it (a cancel came first) has
    /// the command ended at once. No process or thread of this side is
    /// started for it.
    pub fn run_in(
        &self,
        request: &ExecRequest,
        slot: Option<ExecSlot<'_>>,
        stdout: &mut (dyn Write + Send),
        stderr: &mut (dyn Write + Send),
    ) -> Result<ExecExit, Box<WireFailure>> {
        check(request).map_err(|cause| self.failure(cause))?;
        if self.init.is_none() {
            return Err(self.invalid("running command admission"));
        }
        self.live()?;
        trace::mark("exec.endpoint");
        let group = match &slot {
            Some(slot) => Some(self.exec_group(slot)?),
            None => None,
        };
        trace::mark("exec.cgroup_create");
        let at = match &group {
            Some(group) => group.clone(),
            None => cgroup::leaf(&self.cgroup),
        };
        let outcome = self.start_in(request, &at, slot, stdout, stderr);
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

    /// Forgets the commands of Workspace `workspace`, which is gone: their
    /// group ([`cgroup::remove_workspace`]).
    pub fn forget_workspace(&self, workspace: &str) {
        if stop::component(workspace) {
            cgroup::remove_workspace(&self.cgroup, workspace);
        }
    }

    /// The group of the command `slot` names, made new. The slot is told
    /// it only once the command runs in it ([`Sandbox::start_in`]).
    fn exec_group(&self, slot: &ExecSlot<'_>) -> Result<PathBuf, Box<WireFailure>> {
        if !stop::component(slot.workspace) || !stop::component(slot.exec) {
            return Err(self.failure(RuntimeError::Protocol("exec group names")));
        }
        let group = cgroup::exec_path(&self.cgroup, slot.workspace, slot.exec);
        cgroup::create_exec(&group).map_err(|error| self.io(error))?;
        Ok(group)
    }

    /// Has the init stage start `request` in group `group` and waits for its
    /// end; `slot` is told the group once the command runs in it. This
    /// side's ends of the streams are ready before it is asked, so nothing
    /// is left to fail between the command's start and its wait.
    fn start_in(
        &self,
        request: &ExecRequest,
        group: &Path,
        slot: Option<ExecSlot<'_>>,
        stdout: &mut (dyn Write + Send),
        stderr: &mut (dyn Write + Send),
    ) -> Result<ExecExit, Box<WireFailure>> {
        let program = self.program(request)?;
        let made = Start::new(group, request.stdin.is_some()).and_then(|(start, held)| {
            streams::set_nonblocking(held.stdout.as_fd())?;
            streams::set_nonblocking(held.stderr.as_fd())?;
            if let Some(stdin) = &held.stdin {
                streams::set_nonblocking(stdin.as_fd())?;
            }
            Ok((start, held))
        });
        let (start, mut held) = made.map_err(|error| self.io(error))?;
        start
            .ask(self.directory())
            .map_err(|error| match error.kind() {
                io::ErrorKind::NotFound => {
                    WireFailure::local(RuntimeError::Unsupported(NO_COMMANDS))
                }
                // it ended since it was last looked at
                io::ErrorKind::ConnectionRefused => self.invalid(NO_STATUS),
                _ => self.io(error),
            })?;
        let why = held.run(&program);
        trace::mark("exec.start");
        let Held {
            ended,
            stdout: out,
            stderr: err,
            stdin,
            ..
        } = held;
        let mut end = streams::End::on(ended);
        if let Some(why) = why {
            // its process ends in the group, which is empty only then
            end.hear();
            let why = format!("namespaces exec: the command did not start: {why}");
            return Err(self.io(io::Error::other(why)));
        }
        let refused = slot.and_then(|slot| told(group, slot));
        let driven = streams::drive(
            end,
            (Some(out), Some(err)),
            (stdin.map(streams::Input::Socket), request.stdin.as_deref()),
            (stdout, stderr),
        );
        trace::mark("exec.run");
        let attempted = |error| {
            let mut failure = self.io(error);
            failure.attempted = true;
            failure
        };
        let driven = driven.map_err(attempted)?;
        if let Some(error) = refused {
            return Err(attempted(error));
        }
        // the init stage ended before it saw the command end (the Sandbox
        // was stopped under it): a reported failure, never an exit code
        let code = (driven.status)
            .and_then(|status| {
                (status.code()).or_else(|| status.signal().map(|signal| 128 + signal))
            })
            .ok_or_else(|| self.invalid(NO_STATUS))?;
        Ok(ExecExit {
            code,
            pid: None,
            stdout_bytes: driven.stdout_bytes,
            stderr_bytes: driven.stderr_bytes,
            output_held: driven.output_held,
        })
    }

    /// What `request` runs: its arguments, with its image's environment,
    /// then its own, and the runtime layer's `bin` at the end of its `PATH`
    /// in a Sandbox that has the layer (R5), so an image with no `bash`
    /// still runs one.
    fn program(&self, request: &ExecRequest) -> Result<Program, Box<WireFailure>> {
        let image = self.image_environment()?;
        let path = search_path();
        let mut environment =
            environment::compose(&path.to_string_lossy(), &image, &request.environment);
        if self.paths.runtime.is_dir() {
            if let Some((_, path)) = environment.iter_mut().find(|(name, _)| name == "PATH") {
                let from = match path.is_empty() {
                    true => search_path(),
                    false => OsStr::new(path).to_owned(),
                };
                *path = runtime::search_path(&from, Path::new(runtime::GUEST))
                    .to_string_lossy()
                    .into_owned();
            }
        }
        Ok(Program {
            identity: request.identity,
            directory: request.directory.clone(),
            arguments: request.arguments.clone(),
            environment,
            inherited: Inherited::of_this_process().map_err(|error| self.io(error))?,
        })
    }

    /// The entries of the Sandbox's image environment file, opened through
    /// no link and read up to its limit; none in a Sandbox made before it
    /// was written.
    fn image_environment(&self) -> Result<Vec<String>, Box<WireFailure>> {
        let path = &self.paths.image_environment;
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_file() => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Ok(_) => return Err(self.invalid("the Sandbox's image environment is not a file")),
            Err(error) => return Err(self.io(error)),
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits())
            .open(path)
            .map_err(|error| self.io(error))?;
        let mut bytes = Vec::new();
        file.take(environment::MAX as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| self.io(error))?;
        environment::decode(&bytes).map_err(|cause| self.failure(cause))
    }
}

/// Tells `slot` the stop handle of its command, which runs in group `path`.
/// A slot that refuses it as interrupted (a cancel came first) has the
/// command ended at once with the kill and runs on to its exit, which then
/// reports the signal; any other refusal ends it too and is returned.
fn told(path: &Path, slot: ExecSlot<'_>) -> Option<io::Error> {
    let handle = Stop::Cgroup {
        path: path.to_path_buf(),
    };
    let error = (slot.spawned)(&handle).err()?;
    // the cancel was answered as SIGKILL: no SIGTERM first, which a
    // default disposition makes fatal at once and reports as 143
    let _ = stop::kill(&handle);
    (error.kind() != io::ErrorKind::Interrupted).then_some(error)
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
