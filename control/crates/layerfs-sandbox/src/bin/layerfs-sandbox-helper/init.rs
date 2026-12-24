//! The two init stages. The outer one creates the namespaces, joins the
//! cgroup and wires the Sandbox's own network, whose namespace it then
//! holds; its first child, the inner one, is PID 1 of the new PID
//! namespace, so it builds the private root and reaps, forever (records
//! layout 4): it starts no daemon. Each Store's daemon is started later by
//! the `daemon` stage, which enters the inner stage's namespaces, and is
//! reparented to the inner stage, which reaps it; a daemon's end ends only
//! that daemon, and the Sandbox ends only with its cgroup's `cgroup.kill`.
//! The inner stage and its daemons stay on the machine's network: a
//! daemon's loopback listener, the worker's dial and its Store connection
//! are unchanged. Only commands are on the Sandbox's network: the outer
//! stage starts each one as a child of its own (`commands`), so it also
//! holds the commands' own mount view
//! (`root::commands_view`): the daemon's directory covered, and, where the
//! launcher wrote the Sandbox a resolver file (the spec's `resolver`), that
//! file, while the daemon still resolves through the machine's own. The
//! inner stage, once its root is built and shared, says so on its standard
//! input, a socket to the outer one; once the outer one made the view, it
//! answers the inner one and writes `ready` in the Sandbox's directory: the
//! inner stage's host process id, which the launcher waits for.
//! Neither stage retries anything: a failure ends the stage and is written
//! to the Sandbox's daemon log, which the start's error keeps.
use super::{commands::Commands, netns, root};
use layerfs_sandbox::namespaces::default_signals;
use layerfs_sandbox::HelperSpec;
use nix::{
    sched::{setns, unshare, CloneFlags},
    unistd::Pid,
};
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::fd::{AsFd, OwnedFd},
    os::unix::net::UnixStream,
    path::Path,
    process::{Command, Stdio},
};

/// What the inner stage says once the root is built, pivoted and shared.
const BUILT: u8 = b'b';
/// What the outer stage answers once the commands' view is made.
const VIEW: u8 = b'v';
/// The file in the Sandbox's directory the outer stage writes once the
/// Sandbox is ready: the inner stage's host process id and a newline.
const READY: &str = "ready";
/// Pause of an inner stage with no child left to reap.
const IDLE: std::time::Duration = std::time::Duration::from_millis(200);

/// The outer init stage: joins the Sandbox's cgroup, becomes the first
/// process of its mount, PID and IPC namespaces, wires the Sandbox's network
/// (`netns::wire`), starts the inner stage on the machine's network and
/// then holds the Sandbox's. Once the commands' view is made it writes
/// [`READY`] and starts the Sandbox's commands ([`Commands`]). It ends only
/// when the inner stage does, whose exit code it answers, and the Sandbox's
/// network with it.
pub(super) fn outer(spec_path: &Path) -> Result<i32, String> {
    // nothing of whoever created the Sandbox reaches its commands: their
    // ignored signals would be the stage's and every command's, and an
    // ignored SIGCHLD would leave every Exec waiting for an end the kernel
    // reaped without a word (F6)
    default_signals().map_err(|error| format!("restoring the signals of a command: {error}"))?;
    // its commands get this process's session and umask: a session of its
    // own, so none has the terminal of whoever created the Sandbox, and the
    // umask a machine's worker has, whoever that was
    nix::unistd::setsid().map_err(|error| format!("starting a session: {error}"))?;
    nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o022));
    let spec = read(spec_path)?;
    join(&spec.cgroup)?;
    unshare(CloneFlags::CLONE_NEWNS | CloneFlags::CLONE_NEWPID | CloneFlags::CLONE_NEWIPC)
        .map_err(|error| format!("creating the Sandbox's namespaces: {error}"))?;
    // this mount namespace is the Sandbox's alone: nothing it mounts
    // propagates back to the VM's own mount tree
    nix::mount::mount(
        None::<&Path>,
        Path::new("/"),
        None::<&str>,
        nix::mount::MsFlags::MS_REC | nix::mount::MsFlags::MS_PRIVATE,
        None::<&str>,
    )
    .map_err(|error| format!("making the Sandbox's mount tree private: {error}"))?;
    // the Sandbox's directory, opened while this mount namespace still
    // shows it: the inner stage pivots to the private root in this same
    // namespace and the commands' view covers the daemon's folder, so
    // [`READY`] is written through this handle, never by its path
    let directory = File::open(&spec.sandbox)
        .map_err(|error| format!("opening {}: {error}", spec.sandbox.display()))?;
    let commands = Commands::listen(&directory)?;
    let executable =
        std::env::current_exe().map_err(|error| format!("this helper's own path: {error}"))?;
    let (machine, sandbox) = netns::wire(&spec)?;
    // the inner stage, and the daemon it starts, keep the machine's network
    setns(&machine, CloneFlags::CLONE_NEWNET)
        .map_err(|error| format!("returning to the machine's network: {error}"))?;
    let mut command = Command::new(executable);
    command.arg("init-inner").arg("--spec").arg(spec_path);
    // the two stages' gate: one socket pair, the inner stage's end as its
    // standard input
    let (gate, theirs) =
        UnixStream::pair().map_err(|error| format!("the init stages' gate: {error}"))?;
    command.stdin(Stdio::from(OwnedFd::from(theirs)));
    let spawned = command.spawn();
    // the command holds the inner stage's end of the gate: closed here, so
    // the inner stage's exit reads as an end
    drop(command);
    let mut inner =
        spawned.map_err(|error| format!("starting the Sandbox's init stage: {error}"))?;
    // this process holds the Sandbox's network, which every command it
    // starts is on
    if let Err(error) = setns(&sandbox, CloneFlags::CLONE_NEWNET) {
        let _ = inner.kill();
        let _ = inner.wait();
        return Err(format!("holding the Sandbox's network: {error}"));
    }
    drop((machine, sandbox));
    // and its commands' mount view; a failure ends the Sandbox before its
    // daemon starts, so no command ever runs without it
    let viewed = view(gate, spec.resolver.as_deref()).and_then(|made| match made {
        true => ready(&directory, inner.id()),
        false => Ok(()),
    });
    if let Err(error) = viewed {
        let _ = inner.kill();
        let _ = inner.wait();
        return Err(error);
    }
    drop(directory);
    let served = commands.serve(Pid::from_raw(inner.id() as i32));
    if served.is_err() {
        // a stage that gives up takes its Sandbox with it: the inner stage
        // (PID 1) ends, and the kernel ends its namespaces' daemons and
        // commands, so none runs on with no stage to reap or start it and
        // `sandbox remove` finds nothing left to refuse (F3)
        let _ = inner.kill();
        let _ = inner.wait();
    }
    served.map(code)
}

/// The inner init stage, PID 1 of the Sandbox's PID namespace: builds and
/// pivots to the private root, then reaps every process reparented to it
/// (each Store's daemon, a command's orphan), forever, so none is left a
/// zombie. It starts no daemon, and a daemon's end ends nothing else.
///
/// It takes the raw wait status, as the command stage does: an orphan that
/// a real-time signal from 32 to 64 ends has no name a library would know,
/// and failing on it would end process 1 and the whole Sandbox with it (F4).
pub(super) fn inner(spec_path: &Path) -> Result<i32, String> {
    let spec = read(spec_path)?;
    root::build(&spec)?;
    root::pivot(&spec.root)?;
    root::share()?;
    built()?;
    loop {
        match rustix::process::wait(rustix::process::WaitOptions::empty()) {
            Ok(_) => continue,
            Err(rustix::io::Errno::INTR) => continue,
            // nothing to reap yet: the next daemon or command comes later
            Err(rustix::io::Errno::CHILD) => std::thread::sleep(IDLE),
            Err(error) => return Err(format!("reaping the Sandbox's processes: {error}")),
        }
    }
}

/// Writes [`READY`] in the Sandbox's directory, open as `directory`: the
/// inner stage's host process id `inner`, written whole to a temporary name
/// and renamed, so the launcher never reads half of it.
fn ready(directory: &File, inner: u32) -> Result<(), String> {
    use nix::fcntl::{openat, renameat, OFlag};
    use nix::sys::stat::Mode;
    let flags = OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_TRUNC | OFlag::O_CLOEXEC;
    let written = (|| -> std::io::Result<()> {
        let mut file = File::from(openat(
            directory,
            ".ready",
            flags,
            Mode::from_bits_truncate(0o600),
        )?);
        file.write_all(format!("{inner}\n").as_bytes())?;
        Ok(renameat(directory, ".ready", directory, READY)?)
    })();
    written.map_err(|error| format!("writing the Sandbox's {READY}: {error}"))
}

/// The outer stage's half of the gate: once the inner stage says its root
/// is built (end of file instead: it failed, and its own error is in the
/// log; `false`), the commands' view with the `written` resolver file, if
/// any, then the answer that lets the inner stage go on (`true`). Any other
/// byte ends the Sandbox, naming it in the log.
fn view(mut gate: UnixStream, written: Option<&Path>) -> Result<bool, String> {
    let mut said = [0u8; 1];
    match gate.read(&mut said) {
        Ok(1) if said[0] == BUILT => {}
        Ok(0) => return Ok(false),
        Ok(_) => {
            return Err(format!(
                "the init stages' gate: the inner stage said {:?}, not that its root is built",
                char::from(said[0])
            ))
        }
        Err(error) => return Err(format!("reading the init stages' gate: {error}")),
    }
    root::commands_view(written)?;
    gate.write_all(&[VIEW])
        .map_err(|error| format!("answering the init stages' gate: {error}"))?;
    Ok(true)
}

/// The inner stage's half of the gate, on its standard input: says the root
/// is built and waits for the commands' view; anything else ends the stage
/// before the Sandbox is ready.
fn built() -> Result<(), String> {
    let fd: OwnedFd = std::io::stdin()
        .as_fd()
        .try_clone_to_owned()
        .map_err(|error| format!("the init stages' gate: {error}"))?;
    let mut gate = File::from(fd);
    gate.write_all(&[BUILT])
        .map_err(|error| format!("telling the outer stage the root is built: {error}"))?;
    let mut said = [0u8; 1];
    match gate.read(&mut said) {
        Ok(1) if said[0] == VIEW => Ok(()),
        Ok(_) => Err("the outer stage made no commands' view".to_owned()),
        Err(error) => Err(format!("waiting for the commands' view: {error}")),
    }
}

/// The leaf of the Sandbox's cgroup (the spec's `cgroup`), written by the
/// Sandbox's own init stage: every process it creates afterwards inherits
/// it, and each daemon is started inside it, so one write to the Sandbox
/// group's `cgroup.kill` ends them all.
fn join(cgroup: &Path) -> Result<(), String> {
    let pid = nix::unistd::getpid().as_raw();
    let mut file = fs::OpenOptions::new()
        .write(true)
        .open(cgroup.join("cgroup.procs"))
        .map_err(|error| format!("joining the Sandbox's cgroup: {error}"))?;
    file.write_all(pid.to_string().as_bytes())
        .map_err(|error| format!("joining the Sandbox's cgroup: {error}"))
}

pub(super) fn read(spec_path: &Path) -> Result<HelperSpec, String> {
    let bytes =
        fs::read(spec_path).map_err(|error| format!("reading {}: {error}", spec_path.display()))?;
    HelperSpec::parse(&bytes).map_err(|error| format!("reading {}: {error}", spec_path.display()))
}

fn code(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(super::EXIT_FAILURE)
}
