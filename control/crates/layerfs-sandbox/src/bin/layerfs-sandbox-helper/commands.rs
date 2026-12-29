//! The outer init stage's work for as long as the Sandbox lives: it starts
//! the Sandbox's commands. It is where a command runs already: it holds the
//! commands' own mount view and the Sandbox's IPC and network namespaces,
//! and its children are created in the Sandbox's PID namespace. So a command
//! is one fork of this process into the command's group (`clone3` with
//! `CLONE_INTO_CGROUP`, `namespaces::OneThread`; no process ever moves
//! between groups) and one exec, and none runs on the machine's network:
//! this stage serves nobody before it holds the Sandbox's.
//!
//! A command is asked for by one datagram (`namespaces::Start`), which gives
//! this process nothing to read but descriptors. Its child does the rest:
//! it reads what to run, becomes the requested uid:gid with no-new-privs, so
//! file capabilities and setuid bits cannot raise it again, installs the
//! filter that refuses it a user namespace
//! (`namespaces::deny_user_namespaces`, D-8) and execs; one that fails, or
//! panics, says why and ends alone. This process only forks, reaps and says
//! how each command ended, never waits for a peer and never blocks on a
//! command, so it ends only with the inner stage, or where the kernel
//! refuses it its own two descriptors.
//!
//! It is not in a command's group, so a cancel's signals and `cgroup.kill`
//! reach the command and what it started, never this stage, which then says
//! how the command ended. A command whose asker is gone runs on, as one whose
//! worker was killed always did. The Sandbox's own `cgroup.kill` ends this
//! stage with everything else.
use super::EXIT_FAILURE;
use layerfs_sandbox::namespaces::{deny_user_namespaces, listen, OneThread, Program, Start};
use layerfs_sandbox::spawn::Ended;
use nix::{
    errno::Errno,
    poll::{poll, PollFd, PollFlags, PollTimeout},
    sys::{
        signal::{SigSet, Signal},
        signalfd::{SfdFlags, SignalFd},
    },
    unistd::Pid,
};
use rustix::process::{wait, WaitOptions};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{Read, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::{
            net::{UnixDatagram, UnixStream},
            process::{CommandExt, ExitStatusExt},
        },
    },
    process::{Command, ExitStatus, Stdio},
};

/// The stage's socket and its own handles, all opened while its mount
/// namespace still shows the machine's `/proc` and the Sandbox's folder.
pub(super) struct Commands {
    socket: UnixDatagram,
    process: OneThread,
}

impl Commands {
    /// Listens in the Sandbox's folder, open as `sandbox`. What is asked
    /// before [`Commands::serve`] waits in the socket.
    pub(super) fn listen(sandbox: &File) -> Result<Self, String> {
        Ok(Self {
            socket: listen(sandbox)
                .map_err(|error| format!("the Sandbox's socket for commands: {error}"))?,
            process: OneThread::open()
                .map_err(|error| format!("this helper's threads: {error}"))?,
        })
    }

    /// Starts every command asked for and says how each ended, until the
    /// inner stage `inner` ends: its status.
    pub(super) fn serve(self, inner: Pid) -> Result<ExitStatus, String> {
        let mut children = SigSet::empty();
        children.add(Signal::SIGCHLD);
        let ended = (children.thread_block())
            .and_then(|()| {
                SignalFd::with_flags(&children, SfdFlags::SFD_NONBLOCK | SfdFlags::SFD_CLOEXEC)
            })
            .map_err(|error| format!("watching the Sandbox's commands: {error}"))?;
        // each running command and the pipe its end is said on
        let mut running: BTreeMap<Pid, OwnedFd> = BTreeMap::new();
        loop {
            // a child that ended before the signal was blocked is here too
            while let Some((child, status)) = reaped()? {
                if child == inner {
                    return Ok(status);
                }
                if let Some(pipe) = running.remove(&child) {
                    Ended::now(status).say(pipe);
                }
            }
            let mut ready = [
                PollFd::new(self.socket.as_fd(), PollFlags::POLLIN),
                PollFd::new(ended.as_fd(), PollFlags::POLLIN),
            ];
            match poll(&mut ready, PollTimeout::NONE) {
                Ok(_) | Err(Errno::EINTR) => {}
                Err(error) => return Err(format!("waiting for the Sandbox's commands: {error}")),
            }
            let [asked, died] = ready.map(|ready| ready.any() == Some(true));
            if died {
                let _ = ended.read_signal();
            }
            if asked {
                let start = Start::take(&self.socket)
                    .map_err(|error| format!("the Sandbox's socket for commands: {error}"))?;
                if let Some((child, pipe)) = start.and_then(|start| self.start(start)) {
                    running.insert(child, pipe);
                }
            }
        }
    }

    /// Creates the command `start` asks for in its group: its process and
    /// the pipe its end is said on. One that cannot be created there never
    /// runs, and its asker is told why.
    fn start(&self, start: Start) -> Option<(Pid, OwnedFd)> {
        let forked = self.process.fork_into(Some(start.group.as_fd()));
        match forked {
            Ok(None) => become_command(start),
            Ok(Some(child)) => Some((Pid::from_raw(child as i32), start.ended)),
            Err(error) => {
                say(&start.setup, &format!("creating it in its group: {error}"));
                None
            }
        }
    }
}

/// The next child that ended, with its wait status; `None` when none has.
///
/// The raw status is taken, not a library's name for it: a command can be
/// ended by any signal, the real-time ones from 32 to 64 included, and a
/// wait that can name only the signals 1 to 31 fails on those after the
/// kernel has already handed the child over (F1). Every status becomes an
/// [`ExitStatus`], which the asking side answers as 128 plus the signal; a
/// signal a real-time one ended never ends this stage.
fn reaped() -> Result<Option<(Pid, ExitStatus)>, String> {
    loop {
        return match wait(WaitOptions::NOHANG) {
            Ok(Some((child, status))) => Ok(Some((
                Pid::from_raw(child.as_raw_nonzero().get()),
                ExitStatus::from_raw(status.as_raw()),
            ))),
            Ok(None) => Ok(None),
            Err(rustix::io::Errno::INTR) => continue,
            Err(rustix::io::Errno::CHILD) => Ok(None),
            Err(error) => Err(format!("reaping the Sandbox's commands: {error}")),
        };
    }
}

/// The forked child: becomes the command, or says why it could not and ends.
fn become_command(start: Start) -> ! {
    let Start {
        setup,
        stdin,
        stdout,
        stderr,
        ..
    } = start;
    let tried = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run(&setup, stdin, stdout, stderr)
    }));
    let why = tried.unwrap_or_else(|_| "its process panicked before it ran".to_owned());
    say(&setup, &why);
    std::process::exit(EXIT_FAILURE)
}

/// Reads what to run from `setup` and execs it; what stopped it otherwise.
fn run(mut setup: &UnixStream, stdin: Option<OwnedFd>, stdout: OwnedFd, stderr: OwnedFd) -> String {
    let mut said = Vec::new();
    if let Err(error) = setup.read_to_end(&mut said) {
        return format!("reading what to run: {error}");
    }
    let Some(program) = Program::decode(&said) else {
        return "what to run is not readable".to_owned();
    };
    // the asking process's umask, nice value, CPU affinity and resource
    // limits, as a command had them before C58 (F6)
    if let Err(error) = program.inherited.apply() {
        return format!("applying its process settings: {error}");
    }
    let Some((name, rest)) = program.arguments.split_first() else {
        return "nothing to run".to_owned();
    };
    let mut command = Command::new(name);
    command
        .args(rest)
        .uid(program.identity.uid)
        .gid(program.identity.gid)
        .current_dir(&program.directory)
        .env_clear()
        .envs(program.environment)
        .stdin(stdin.map_or_else(Stdio::null, Stdio::from))
        .stdout(stdout)
        .stderr(stderr)
        .process_group(0);
    deny_user_namespaces(&mut command);
    let error = command.exec();
    format!("starting {name}: {error}")
}

/// Says `why` a command does not run to its asker, who may be gone.
fn say(mut setup: &UnixStream, why: &str) {
    let _ = setup.write_all(why.as_bytes());
}
