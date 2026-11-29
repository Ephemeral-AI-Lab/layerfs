//! The daemon stage (records layout 4): starts one Store's daemon inside a
//! running Sandbox. The helper checks that the inner init stage `--inner`
//! names (`<pid>:<start time>`) is still that process, opens its mount, PID
//! and IPC namespaces and the Sandbox's cgroup leaf (the spec's `cgroup`),
//! then forks itself into that leaf (`OneThread::fork_into`, as the exec
//! stage does): the parent, outside it, only waits and ends as the child
//! did. The child enters the three namespaces (not the network one: the
//! daemon stays on the machine's, as the inner stage is), starts the daemon
//! with setup `--config` (a path inside the root) through the spec's
//! command line (`HelperSpec::daemon_command`: the runtime layer's loader and
//! the allocator limits), its output appended to `--log` (a path of this
//! host), prints its host process id on standard output and exits without
//! waiting: the daemon, a child of the Sandbox's PID namespace, is then
//! reparented to the inner stage, which reaps it.
use layerfs_sandbox::namespaces::OneThread;
use nix::{
    sched::{setns, CloneFlags},
    sys::wait::{waitpid, WaitStatus},
    unistd::Pid,
};
use std::{
    ffi::OsString,
    fs::{self, File},
    os::fd::AsFd,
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
    let (pid, start) = run.inner;
    let observed = layerfs_os::process::LocalProcess::observe(pid)
        .map_err(|error| format!("the Sandbox's inner init stage {pid}: {error}"))?;
    if observed.start != start || !observed.alive() {
        return Err(format!(
            "the Sandbox's inner init stage {pid} is not the one its record names"
        ));
    }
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
    setns(mount, CloneFlags::CLONE_NEWNS)
        .map_err(|error| format!("entering the Sandbox's mount namespace: {error}"))?;
    setns(pid_namespace, CloneFlags::CLONE_NEWPID)
        .map_err(|error| format!("entering the Sandbox's PID namespace: {error}"))?;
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
    let started = daemon
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(output)
        .stderr(log)
        .spawn()
        .map_err(|error| format!("starting the daemon: {error}"))?;
    println!("{}", started.id());
    Ok(0)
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
    let inner = inner
        .to_str()
        .and_then(|text| text.split_once(':'))
        .and_then(|(pid, start)| Some((pid.parse().ok()?, start.parse().ok()?)))
        .ok_or_else(usage)?;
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
