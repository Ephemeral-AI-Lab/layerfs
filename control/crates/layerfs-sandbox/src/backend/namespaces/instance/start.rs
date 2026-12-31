//! How a command starts in a running Sandbox: the Sandbox's outer init stage
//! starts it, asked on a socket of its own. That stage lives as long as the
//! Sandbox and is already where a command runs (the commands' mount view,
//! the Sandbox's PID, IPC and network namespaces), so a command is one fork
//! of it into the command's group and one exec: no namespace is entered, and
//! no process or thread waits beside a running command.
//!
//! One command is one datagram on [`SOCKET`], in the Sandbox's folder, which
//! only this machine's root enters and no command sees
//! (`root::commands_view`). The datagram carries the command's descriptors
//! and nothing else ([`Start`]), so the stage reads nothing it could
//! misunderstand. What to run ([`Program`]) follows on one of them, a socket
//! only the command's own process reads: a broken one ends that process
//! alone. The same socket then says why the command does not run, or closes
//! without a word when its exec succeeds; the end of the command comes on a
//! pipe ([`crate::spawn::Ended`]), from the stage, which reaps it.
use crate::CommandIdentity;
use nix::{
    errno::Errno,
    fcntl::OFlag,
    poll::{poll, PollFd, PollFlags, PollTimeout},
    sched::{sched_getaffinity, sched_setaffinity, CpuSet},
    sys::{
        resource::{getrlimit, setrlimit, Resource},
        stat::Mode,
    },
    unistd::Pid,
};
use rustix::net::{
    recvmsg, sendmsg_addr, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags,
    SendAncillaryBuffer, SendAncillaryMessage, SendFlags, SocketAddrUnix,
};
use std::{
    fs::{self, File},
    io::{self, IoSlice, IoSliceMut, Read, Seek, Write},
    mem::MaybeUninit,
    net::Shutdown,
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        unix::{
            fs::OpenOptionsExt,
            net::{UnixDatagram, UnixStream},
        },
    },
    path::Path,
};

/// The socket's name in the Sandbox's folder. A Sandbox an earlier build
/// made has none.
const SOCKET: &str = "commands";
/// A command's descriptors at most: five, and its standard input.
const DESCRIPTORS: usize = 6;
/// Why a command that arrived while the stage had too few free descriptors
/// did not start (N3).
const TOO_FEW_DESCRIPTORS: &str = "the Sandbox's init stage has too few free \
     descriptors for this command (too many commands at once, or a low \
     descriptor limit when the Sandbox was created)";

/// The resource limits [`Inherited`] carries, in the order its `limits` pairs
/// are captured, written and applied: the resources `getrlimit(2)` has on
/// Linux, as their `RLIMIT_*` names.
pub const LIMIT_NAMES: [&str; 16] = [
    "CPU",
    "FSIZE",
    "DATA",
    "STACK",
    "CORE",
    "RSS",
    "NPROC",
    "NOFILE",
    "MEMLOCK",
    "AS",
    "LOCKS",
    "SIGPENDING",
    "MSGQUEUE",
    "NICE",
    "RTPRIO",
    "RTTIME",
];

/// The resource limits [`LIMIT_NAMES`] names, in the same order.
const LIMITS: [Resource; 16] = [
    Resource::RLIMIT_CPU,
    Resource::RLIMIT_FSIZE,
    Resource::RLIMIT_DATA,
    Resource::RLIMIT_STACK,
    Resource::RLIMIT_CORE,
    Resource::RLIMIT_RSS,
    Resource::RLIMIT_NPROC,
    Resource::RLIMIT_NOFILE,
    Resource::RLIMIT_MEMLOCK,
    Resource::RLIMIT_AS,
    Resource::RLIMIT_LOCKS,
    Resource::RLIMIT_SIGPENDING,
    Resource::RLIMIT_MSGQUEUE,
    Resource::RLIMIT_NICE,
    Resource::RLIMIT_RTPRIO,
    Resource::RLIMIT_RTTIME,
];

/// The process settings of the process that runs a command: its umask, nice
/// value, CPU affinity and resource limits.
///
/// On base the helper that started a command was a child of the process that
/// served the Exec, so the command took that process's settings: the caller's
/// on a Linux host's direct route, the worker's on a docker or virtual
/// machine. Since C58 a command is a fork of the init stage, which to the
/// command's creator long outlives; without this it would take the Sandbox
/// creator's settings instead. The asking process captures its own into
/// [`Program`] and the command's process applies them before its exec (F6).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Inherited {
    /// The umask the command runs with.
    pub umask: u32,
    /// The nice value, as `setpriority(2)` takes it.
    pub nice: i32,
    /// The CPUs the command may run on.
    pub cpus: Vec<u32>,
    /// `(soft, hard)` for each of [`LIMIT_NAMES`], in that order.
    pub limits: Vec<(u64, u64)>,
}

impl Inherited {
    /// This process's own settings: the ones a command it asks for gets.
    pub fn of_this_process() -> io::Result<Self> {
        // `/proc/self/status` names the umask; reading it changes nothing,
        // where `umask(2)` would change this process's for every thread.
        let status = fs::read_to_string("/proc/self/status")?;
        let umask = status
            .lines()
            .find_map(|line| line.strip_prefix("Umask:"))
            .and_then(|value| u32::from_str_radix(value.trim(), 8).ok())
            .ok_or_else(|| io::Error::other("this process's umask in /proc/self/status"))?;
        // `/proc/self/stat`'s 19th field is the nice value; the 16th after
        // the command name, which may hold spaces or parentheses.
        let stat = fs::read_to_string("/proc/self/stat")?;
        let nice = stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().nth(16))
            .and_then(|value| value.parse().ok())
            .ok_or_else(|| io::Error::other("this process's nice value in /proc/self/stat"))?;
        let affinity = sched_getaffinity(Pid::from_raw(0)).map_err(io::Error::from)?;
        let cpus = (0..CpuSet::count())
            .filter(|cpu| affinity.is_set(*cpu).unwrap_or(false))
            .map(|cpu| cpu as u32)
            .collect();
        let limits: Vec<(u64, u64)> = (LIMITS.iter())
            .map(|resource| getrlimit(*resource).map_err(io::Error::from))
            .collect::<io::Result<Vec<_>>>()?;
        Ok(Self {
            umask,
            nice,
            cpus,
            limits,
        })
    }

    /// Applies these settings to this process, in the command's process
    /// between its fork and its exec. The nice value first (a resource limit
    /// can bound it), then the CPU affinity, the resource limits and the
    /// umask. A command's process that cannot take them never runs: the
    /// caller is told why it did not start.
    pub fn apply(&self) -> io::Result<()> {
        crate::backend::namespaces::seccomp::set_nice(self.nice)?;
        let mut affinity = CpuSet::new();
        for cpu in &self.cpus {
            affinity.set(*cpu as usize).map_err(io::Error::from)?;
        }
        sched_setaffinity(Pid::from_raw(0), &affinity).map_err(io::Error::from)?;
        for (resource, (soft, hard)) in (LIMITS.iter()).zip(&self.limits) {
            setrlimit(*resource, *soft, *hard).map_err(io::Error::from)?;
        }
        nix::sys::stat::umask(Mode::from_bits_truncate(self.umask));
        Ok(())
    }
}

/// What one command runs, as whom, where and with which environment.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Program {
    pub identity: CommandIdentity,
    /// The folder it starts in, as the Sandbox names it.
    pub directory: String,
    /// The program, looked up on the environment's `PATH` inside the
    /// Sandbox, and its arguments.
    pub arguments: Vec<String>,
    /// Its whole environment.
    pub environment: Vec<(String, String)>,
    /// The asking process's own settings, which the command's process takes
    /// before it execs.
    pub inherited: Inherited,
}

impl Program {
    /// Its fields as texts, each ended by a NUL, which none can hold: uid,
    /// gid, folder, how many arguments and how many variables, its inherited
    /// settings (umask in octal, nice, CPU ids, resource limit pairs), then
    /// the arguments and the variables.
    pub fn encode(&self) -> Vec<u8> {
        let inherited = &self.inherited;
        let mut out = format!(
            "{}\0{}\0{}\0{}\0{}\0{:o}\0{}\0{}\0",
            self.identity.uid,
            self.identity.gid,
            self.directory,
            self.arguments.len(),
            self.environment.len(),
            inherited.umask,
            inherited.nice,
            inherited.cpus.len()
        );
        for cpu in &inherited.cpus {
            out.push_str(&format!("{cpu}\0"));
        }
        out.push_str(&format!("{}\0", inherited.limits.len()));
        for (soft, hard) in &inherited.limits {
            out.push_str(&format!("{soft}\0{hard}\0"));
        }
        for argument in &self.arguments {
            out.push_str(argument);
            out.push('\0');
        }
        for (name, value) in &self.environment {
            out.push_str(name);
            out.push('=');
            out.push_str(value);
            out.push('\0');
        }
        out.into_bytes()
    }

    /// The program [`Program::encode`] wrote; `None` for anything else, the
    /// part an asker that was killed left included.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let mut fields = std::str::from_utf8(bytes)
            .ok()?
            .strip_suffix('\0')?
            .split('\0');
        let identity = CommandIdentity {
            uid: fields.next()?.parse().ok().filter(|uid| *uid != 0)?,
            gid: fields.next()?.parse().ok().filter(|gid| *gid != 0)?,
        };
        let directory = fields.next()?.to_owned();
        let count: usize = fields.next()?.parse().ok()?;
        let variables: usize = fields.next()?.parse().ok()?;
        let umask = u32::from_str_radix(fields.next()?, 8).ok()?;
        let nice: i32 = fields.next()?.parse().ok()?;
        let cpu_count: usize = fields.next()?.parse().ok()?;
        if cpu_count > CpuSet::count() {
            return None;
        }
        let mut cpus = Vec::with_capacity(cpu_count);
        for _ in 0..cpu_count {
            let cpu: u32 = fields.next()?.parse().ok()?;
            if cpu as usize >= CpuSet::count() {
                return None;
            }
            cpus.push(cpu);
        }
        let limit_count: usize = fields.next()?.parse().ok()?;
        if limit_count != LIMITS.len() {
            return None;
        }
        let mut limits = Vec::with_capacity(limit_count);
        for _ in 0..limit_count {
            let soft: u64 = fields.next()?.parse().ok()?;
            let hard: u64 = fields.next()?.parse().ok()?;
            limits.push((soft, hard));
        }
        let arguments: Vec<String> = fields.by_ref().take(count).map(str::to_owned).collect();
        let environment = fields
            .map(|entry| {
                let (name, value) = entry.split_once('=')?;
                Some((name.to_owned(), value.to_owned()))
            })
            .collect::<Option<Vec<_>>>()?;
        if arguments.is_empty() || arguments.len() != count || environment.len() != variables {
            return None;
        }
        Some(Self {
            identity,
            directory,
            arguments,
            environment,
            inherited: Inherited {
                umask,
                nice,
                cpus,
                limits,
            },
        })
    }
}

/// One command's descriptors, as the init stage gets them.
#[derive(Debug)]
pub struct Start {
    /// The socket [`Program`] comes on, and why the command does not run
    /// leaves on.
    pub setup: UnixStream,
    /// The pipe its end is said on.
    pub ended: OwnedFd,
    /// The cgroup it is created in.
    pub group: OwnedFd,
    pub stdout: OwnedFd,
    pub stderr: OwnedFd,
    /// Its standard input; `/dev/null` with none.
    pub stdin: Option<OwnedFd>,
}

/// The other ends of a [`Start`], as the run that asked keeps them.
#[derive(Debug)]
pub(crate) struct Held {
    pub(crate) setup: UnixStream,
    pub(crate) ended: OwnedFd,
    pub(crate) stdout: File,
    pub(crate) stderr: File,
    pub(crate) stdin: Option<UnixStream>,
}

impl Start {
    /// The descriptors of a command in group `group`, with a standard input
    /// when `stdin`, and this process's ends of them.
    pub(crate) fn new(group: &Path, stdin: bool) -> io::Result<(Self, Held)> {
        let group = fs::OpenOptions::new()
            .read(true)
            .custom_flags(OFlag::O_DIRECTORY.bits())
            .open(group)?;
        let pipe = || nix::unistd::pipe2(OFlag::O_CLOEXEC);
        let (setup, their_setup) = UnixStream::pair()?;
        let (ended, their_ended) = pipe()?;
        let (stdout, their_stdout) = pipe()?;
        let (stderr, their_stderr) = pipe()?;
        let (stdin, their_stdin) = match stdin {
            true => UnixStream::pair().map(|(ours, theirs)| (Some(ours), Some(theirs)))?,
            false => (None, None),
        };
        let theirs = Self {
            setup: their_setup,
            ended: their_ended,
            group: group.into(),
            stdout: their_stdout,
            stderr: their_stderr,
            stdin: their_stdin.map(OwnedFd::from),
        };
        let ours = Held {
            setup,
            ended,
            stdout: stdout.into(),
            stderr: stderr.into(),
            stdin,
        };
        Ok((theirs, ours))
    }

    /// Asks the init stage of the Sandbox in folder `sandbox` to start it:
    /// one datagram, sent once; the stage alone holds the descriptors then.
    /// `NotFound` is a Sandbox whose stage takes no commands.
    pub fn ask(self, sandbox: &Path) -> io::Result<()> {
        let folder = fs::OpenOptions::new()
            .read(true)
            .custom_flags(OFlag::O_DIRECTORY.bits())
            .open(sandbox)?;
        let address = SocketAddrUnix::new(within(&folder))?;
        let socket = UnixDatagram::unbound()?;
        let mut descriptors = vec![
            self.setup.as_fd(),
            self.ended.as_fd(),
            self.group.as_fd(),
            self.stdout.as_fd(),
            self.stderr.as_fd(),
        ];
        descriptors.extend(self.stdin.as_ref().map(AsFd::as_fd));
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(DESCRIPTORS))];
        let mut control = SendAncillaryBuffer::new(&mut space);
        control.push(SendAncillaryMessage::ScmRights(&descriptors));
        let word = [IoSlice::new(b"c")];
        rustix::io::retry_on_intr(|| {
            sendmsg_addr(&socket, &address, &word, &mut control, SendFlags::NOSIGNAL)
        })?;
        Ok(())
    }

    /// The init stage's half: the command the next datagram on `socket`
    /// asks for. `None` for a datagram another user sent, or one without
    /// these descriptors: they are closed, which tells whoever holds the
    /// other ends, and nothing starts.
    pub fn take(socket: &UnixDatagram) -> io::Result<Option<Self>> {
        let mut byte = [0u8; 1];
        let mut space =
            [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(DESCRIPTORS), ScmCredentials(1))];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        let message = rustix::io::retry_on_intr(|| {
            let mut word = [IoSliceMut::new(&mut byte)];
            recvmsg(socket, &mut word, &mut control, RecvFlags::CMSG_CLOEXEC)
        })?;
        let (mut sender, mut descriptors) = (None, Vec::new());
        for part in control.drain() {
            match part {
                RecvAncillaryMessage::ScmRights(sent) => descriptors.extend(sent),
                RecvAncillaryMessage::ScmCredentials(user) => sender = Some(user.uid),
                _ => {}
            }
        }
        let ours = sender.is_some_and(|user| user.as_raw() == nix::unistd::geteuid().as_raw());
        let mut next = descriptors.into_iter();
        let setup = next.next();
        if !ours {
            return Ok(None);
        }
        if message.flags.contains(ReturnFlags::CTRUNC) {
            // The stage's descriptor table was too small for the whole message:
            // one descriptor per running command, and six for a command with
            // standard input. The first descriptor, its setup socket, arrived:
            // say why on it, so the asker answers "the command did not start"
            // instead of waiting for an end nobody will report (N3).
            if let Some(setup) = setup {
                let mut setup = UnixStream::from(setup);
                let _ = setup.write_all(TOO_FEW_DESCRIPTORS.as_bytes());
            }
            return Ok(None);
        }
        let (Some(setup), Some(ended), Some(group), Some(stdout), Some(stderr)) =
            (setup, next.next(), next.next(), next.next(), next.next())
        else {
            return Ok(None);
        };
        Ok(Some(Self {
            setup: UnixStream::from(setup),
            ended,
            group,
            stdout,
            stderr,
            stdin: next.next(),
        }))
    }
}

/// The init stage's socket in the Sandbox's folder, open as `sandbox`: it
/// says who sent each datagram, and only its owner, root, may send one.
pub fn listen(sandbox: &File) -> io::Result<UnixDatagram> {
    let at = within(sandbox);
    let socket = UnixDatagram::unbound()?;
    rustix::net::sockopt::set_socket_passcred(&socket, true)?;
    rustix::net::bind(&socket, &SocketAddrUnix::new(&at)?)?;
    fs::set_permissions(&at, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    Ok(socket)
}

/// [`SOCKET`] in the open folder `sandbox`, by a path as short as a socket's
/// address must be, however long the folder's own is.
fn within(sandbox: &File) -> String {
    format!("/proc/self/fd/{}/{SOCKET}", sandbox.as_raw_fd())
}

impl Held {
    /// Waits until the command's process is in `group`, where it waits for
    /// its program; false when none came, and `setup` has the reason. The
    /// kernel wakes a poll of `cgroup.events` when the group gets its first
    /// process.
    pub(crate) fn created(&self, group: &Path) -> io::Result<bool> {
        let mut events = File::open(group.join("cgroup.events"))?;
        loop {
            let mut text = String::new();
            events.rewind()?;
            events.read_to_string(&mut text)?;
            if text.lines().any(|line| line == "populated 1") {
                return Ok(true);
            }
            let mut ready = [
                PollFd::new(events.as_fd(), PollFlags::POLLPRI),
                PollFd::new(self.setup.as_fd(), PollFlags::POLLIN),
            ];
            match poll(&mut ready, PollTimeout::NONE) {
                Ok(_) if ready[1].any() == Some(true) => return Ok(false),
                Ok(_) | Err(Errno::EINTR) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Sends `program` to the command's process and waits until it runs, or
    /// answers why it does not. A process that ended before it read all of
    /// it (a cancel came first) says nothing here: its end does.
    pub(crate) fn run(&mut self, program: &Program) -> Option<String> {
        let _ = (self.setup.write_all(&program.encode()))
            .and_then(|()| self.setup.shutdown(Shutdown::Write));
        let mut why = Vec::new();
        let _ = self.setup.read_to_end(&mut why);
        (!why.is_empty()).then(|| String::from_utf8_lossy(&why).into_owned())
    }
}
