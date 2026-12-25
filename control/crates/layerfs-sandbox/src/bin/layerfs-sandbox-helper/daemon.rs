//! The daemon stage (records layout 4): starts one Store's daemon inside a
//! running Sandbox. The helper checks that the inner init stage `--inner`
//! names (`<pid>:<start time>`) is still that process, opens its mount, PID
//! and IPC namespaces and the Sandbox's cgroup leaf (the spec's `cgroup`),
//! then forks itself into that leaf (`OneThread::fork_into`, as the init
//! stage forks a command into its group): the parent, outside it, only
//! waits and ends as the child did. The child enters the Sandbox's PID namespace, which only its own
//! children join, and forks once more: an orphan goes to the reaper of its
//! last parent's PID namespace, so the daemon's parent must be inside the
//! Sandbox's for the inner stage to adopt it, not the machine's PID 1. That
//! second child enters the mount and IPC namespaces (not the network one:
//! the daemon stays on the machine's, as the inner stage is), starts the
//! daemon with setup `--config` (a path inside the root) through the spec's
//! command line (`HelperSpec::daemon_command`: the runtime layer's loader
//! and the allocator limits), its output appended to `--log` (a path of
//! this host), sends its process id to the first child as the credentials
//! of one message (`SCM_CREDENTIALS`: the kernel gives it as the receiver
//! sees it, the host's id) and exits without waiting. The first child
//! prints that host process id on standard output and ends as the second
//! did; the daemon, orphaned inside the Sandbox's PID namespace, is
//! reparented to the inner stage, which reaps it.
use layerfs_sandbox::namespaces::OneThread;
use layerfs_sandbox::HelperSpec;
use nix::{
    sched::{setns, CloneFlags},
    sys::socket::{
        recvmsg, sendmsg, setsockopt, socketpair, sockopt::PassCred, AddressFamily, ControlMessage,
        ControlMessageOwned, MsgFlags, SockFlag, SockType, UnixCredentials,
    },
    sys::wait::{waitpid, WaitStatus},
    unistd::Pid,
};
use std::{
    ffi::OsString,
    fs::{self, File},
    io::{IoSlice, IoSliceMut},
    os::fd::{AsFd, AsRawFd, OwnedFd},
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
    process::Stdio,
};

/// One parsed daemon stage.
struct Run {
    spec: PathBuf,
    inner: (u32, u64),
    config: PathBuf,
    log: PathBuf,
}

/// Starts one daemon and exits 0 once it is started, its host process id
/// printed; any failure before that is this stage's own.
pub(super) fn run(arguments: &[OsString]) -> Result<i32, String> {
    let run = parse(arguments)?;
    let spec = super::init::read(&run.spec)?;
    let pid = inner_stage(run.inner)?;
    // opened before the Sandbox's mount namespace hides these host paths
    let log = fs::OpenOptions::new()
        .append(true)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(&run.log)
        .map_err(|error| format!("opening {}: {error}", run.log.display()))?;
    let open = |name: &str| {
        File::open(format!("/proc/{pid}/ns/{name}"))
            .map_err(|error| format!("opening the Sandbox's {name} namespace: {error}"))
    };
    let (mount, pid_namespace, ipc) = (open("mnt")?, open("pid")?, open("ipc")?);
    let process = OneThread::open().map_err(|error| format!("this helper's threads: {error}"))?;
    let group = fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_DIRECTORY)
        .open(&spec.cgroup)
        .map_err(|error| format!("opening {}: {error}", spec.cgroup.display()))?;
    let fork = process.fork_into(Some(group.as_fd()));
    match fork.map_err(|error| format!("starting in the Sandbox's cgroup: {error}"))? {
        Some(child) => return Ok(mirror(Pid::from_raw(child as i32))),
        None => drop(group),
    }
    setns(pid_namespace, CloneFlags::CLONE_NEWPID)
        .map_err(|error| format!("entering the Sandbox's PID namespace: {error}"))?;
    let (ours, theirs) = socketpair(
        AddressFamily::Unix,
        SockType::SeqPacket,
        None,
        SockFlag::SOCK_CLOEXEC,
    )
    .map_err(|error| format!("the daemon's id channel: {error}"))?;
    setsockopt(&ours, PassCred, &true)
        .map_err(|error| format!("the daemon's id channel: {error}"))?;
    let fork = process.fork_into(None);
    match fork.map_err(|error| format!("starting in the Sandbox's PID namespace: {error}"))? {
        Some(parent) => {
            drop(theirs);
            let received = received(&ours);
            match (mirror(Pid::from_raw(parent as i32)), received) {
                (0, Ok(pid)) => {
                    println!("{pid}");
                    Ok(0)
                }
                (0, Err(error)) => Err(error),
                (code, _) => Ok(code),
            }
        }
        None => {
            drop(ours);
            start(&run, &spec, log, (mount, ipc), &theirs)
        }
    }
}

/// The second child's work: enters the mount and IPC namespaces, starts
/// the daemon and sends its id on `channel`; a daemon whose id cannot be
/// sent is killed, as nothing could name it.
fn start(
    run: &Run,
    spec: &HelperSpec,
    log: File,
    (mount, ipc): (File, File),
    channel: &OwnedFd,
) -> Result<i32, String> {
    setns(mount, CloneFlags::CLONE_NEWNS)
        .map_err(|error| format!("entering the Sandbox's mount namespace: {error}"))?;
    setns(ipc, CloneFlags::CLONE_NEWIPC)
        .map_err(|error| format!("entering the Sandbox's IPC namespace: {error}"))?;
    let mut daemon = spec
        .daemon_command(&run.config)
        .map_err(|error| format!("starting the daemon: {error}"))?;
    // nothing reaches the loader but the bundle's libraries
    for (name, _) in std::env::vars_os() {
        if name.to_str().is_some_and(|name| name.starts_with("LD_")) {
            daemon.env_remove(name);
        }
    }
    let output = log
        .try_clone()
        .map_err(|error| format!("the daemon's log: {error}"))?;
    let mut started = daemon
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(output)
        .stderr(log)
        .spawn()
        .map_err(|error| format!("starting the daemon: {error}"))?;
    let credentials = UnixCredentials::from(nix::libc::ucred {
        pid: started.id() as nix::libc::pid_t,
        uid: nix::unistd::getuid().as_raw(),
        gid: nix::unistd::getgid().as_raw(),
    });
    let sent = sendmsg::<()>(
        channel.as_raw_fd(),
        &[IoSlice::new(b"d")],
        &[ControlMessage::ScmCredentials(&credentials)],
        MsgFlags::empty(),
        None,
    );
    if let Err(error) = sent {
        let _ = started.kill();
        let _ = started.wait();
        return Err(format!("sending the daemon's id: {error}"));
    }
    Ok(0)
}

/// The daemon's host process id, from the credentials of the one message
/// the second child sends on `channel`; none (it ended first) is refused.
fn received(channel: &OwnedFd) -> Result<u32, String> {
    let mut byte = [0u8; 1];
    let mut iov = [IoSliceMut::new(&mut byte)];
    let mut space = nix::cmsg_space!(UnixCredentials);
    let message = loop {
        match recvmsg::<()>(
            channel.as_raw_fd(),
            &mut iov,
            Some(&mut space),
            MsgFlags::empty(),
        ) {
            Err(nix::errno::Errno::EINTR) => continue,
            other => break other.map_err(|error| format!("reading the daemon's id: {error}"))?,
        }
    };
    let cmsgs = message
        .cmsgs()
        .map_err(|error| format!("reading the daemon's id: {error}"))?;
    for cmsg in cmsgs {
        if let ControlMessageOwned::ScmCredentials(credentials) = cmsg {
            return u32::try_from(credentials.pid())
                .ok()
                .filter(|pid| *pid > 0)
                .ok_or_else(|| "the daemon's id is not in this PID namespace".to_owned());
        }
    }
    Err("the daemon was not started: no id was sent".to_owned())
}

/// Checks that the inner init stage `(pid, start time)` names is still that
/// process, and gives its pid.
pub(super) fn inner_stage((pid, start): (u32, u64)) -> Result<u32, String> {
    let observed = layerfs_os::process::LocalProcess::observe(pid)
        .map_err(|error| format!("the Sandbox's inner init stage {pid}: {error}"))?;
    if observed.start != start || !observed.alive() {
        return Err(format!(
            "the Sandbox's inner init stage {pid} is not the one its record names"
        ));
    }
    Ok(pid)
}

/// `<pid>:<start time>`, as `--inner` gives it.
pub(super) fn inner_of(value: &OsString) -> Option<(u32, u64)> {
    let (pid, start) = value.to_str()?.split_once(':')?;
    Some((pid.parse().ok()?, start.parse().ok()?))
}

/// Waits for the child that started the daemon and ends as it did.
fn mirror(child: Pid) -> i32 {
    loop {
        match waitpid(child, None) {
            Ok(WaitStatus::Exited(_, code)) => return code,
            Ok(WaitStatus::Signaled(_, signal, _)) => return 128 + signal as i32,
            Ok(_) | Err(nix::errno::Errno::EINTR) => continue,
            Err(_) => return super::EXIT_FAILURE,
        }
    }
}

/// `--spec <file> --inner <pid>:<start> --config <file> --log <file>`, in
/// that order.
fn parse(arguments: &[OsString]) -> Result<Run, String> {
    let usage = || super::USAGE.to_owned();
    let [spec_flag, spec, inner_flag, inner, config_flag, config, log_flag, log] = arguments else {
        return Err(usage());
    };
    let flags = [spec_flag, inner_flag, config_flag, log_flag];
    let named = ["--spec", "--inner", "--config", "--log"];
    if flags.iter().zip(named).any(|(flag, name)| *flag != name) {
        return Err(usage());
    }
    let inner = inner_of(inner).ok_or_else(usage)?;
    let path = |value: &OsString| {
        let path = PathBuf::from(value);
        match path.is_absolute() {
            true => Ok(path),
            false => Err(usage()),
        }
    };
    Ok(Run {
        spec: path(spec)?,
        inner,
        config: path(config)?,
        log: path(log)?,
    })
}
