//! The concrete runtimes a Sandbox can run on: one enum names the deployment's
//! choice, [`Sandbox`] is the launched owner of an environment over it, and
//! [`Daemon`] the owner of one Store's daemon in it (records layout 4). What is fixed per
//! backend (capabilities) comes from its `BackendAdapter` (`backend::adapter`);
//! each provider and Sandbox is a concrete type, matched here.
#[cfg(target_os = "linux")]
use crate::backend::namespaces::{self, NamespaceProvider};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::backend::process;
use crate::backend::{adapter, Backend};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::process::ProcessProvider;
use crate::{
    Bind, ExecExit, LaunchPhase, LaunchRequest, LocalRecord, ProviderCapabilities,
    SandboxInspection, SandboxRecord,
};
use crate::{ContainerId, ExecRequest, ExecSlot, RuntimeError, Stop, WireFailure};
use std::{fmt, io::Write, net::SocketAddr, path::PathBuf};

/// One deployment's runtime choice, kept for every Sandbox it starts.
///
/// A Sandbox's record names the variant that made it; a platform without a
/// runtime is refused before any effect, never replaced by another backend.
#[derive(Clone, Debug)]
pub enum Runtime {
    /// A local daemon process as this user: loopback NFS on macOS; on
    /// Linux FUSE through `fusermount3`, for the host environment only.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Process(ProcessProvider),
    /// A root daemon in its own mount, PID and IPC namespaces and cgroup,
    /// commands entering them as a nonroot identity (Linux).
    #[cfg(target_os = "linux")]
    Namespaces(NamespaceProvider),
}

impl Runtime {
    /// The backend this runtime is.
    pub fn backend(&self) -> Backend {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(_) => Backend::Process,
            #[cfg(target_os = "linux")]
            Self::Namespaces(_) => Backend::Namespaces,
        }
    }

    pub fn capabilities(&self) -> Result<ProviderCapabilities, RuntimeError> {
        Ok(adapter(self.backend()).capabilities())
    }

    /// Local resource ownership, checked by API before encoding daemon topology.
    /// Nonlocal providers return None. No resource is created by this observation.
    pub fn local_directory(&self, name: &str) -> Result<Option<PathBuf>, RuntimeError> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(provider) => provider.paths(name).map(|paths| Some(paths.directory)),
            #[cfg(target_os = "linux")]
            Self::Namespaces(provider) => provider.paths(name).map(|paths| Some(paths.directory)),
        }
    }

    /// The named process Sandbox's paths, for its daemon setup.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn native_paths(&self, name: &str) -> Result<crate::spawn::LocalPaths, RuntimeError> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(provider) => provider.paths(name),
            #[cfg(target_os = "linux")]
            Self::Namespaces(provider) => provider.paths(name),
        }
    }

    /// Starts one Store's daemon once in running environment `env`
    /// (`request.name` names its folder `daemon/<store>`); a failed start
    /// keeps what it made.
    pub fn start_daemon(
        &self,
        env: &Sandbox,
        request: LaunchRequest,
    ) -> Result<Daemon, Box<DaemonFailure>> {
        match (self, env) {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            (Self::Process(provider), Sandbox::Process(env)) => provider
                .start_daemon(env, request)
                .map(Daemon::Process)
                .map_err(|failure| {
                    let LaunchFailure {
                        phase,
                        instance,
                        cause,
                    } = *failure;
                    // one arm on macOS, two on Linux
                    #[cfg_attr(target_os = "macos", allow(clippy::bind_instead_of_map))]
                    let daemon = instance.and_then(|instance| match *instance {
                        Sandbox::Process(daemon) => Some(Box::new(Daemon::Process(daemon))),
                        #[cfg(target_os = "linux")]
                        Sandbox::Namespaces(_) => None,
                    });
                    Box::new(DaemonFailure {
                        phase,
                        daemon,
                        cause,
                    })
                }),
            #[cfg(target_os = "linux")]
            (Self::Namespaces(provider), Sandbox::Namespaces(env)) => provider
                .start_daemon(env, &request)
                .map(|daemon| Daemon::Namespaces(Box::new(daemon)))
                .map_err(|failure| {
                    Box::new(DaemonFailure {
                        phase: failure.phase,
                        daemon: (failure.daemon)
                            .map(|daemon| Box::new(Daemon::Namespaces(Box::new(daemon)))),
                        cause: failure.cause,
                    })
                }),
            // a daemon starts on its environment's own runtime
            #[cfg(target_os = "linux")]
            _ => Err(Box::new(DaemonFailure {
                phase: LaunchPhase::Validate,
                daemon: None,
                cause: RuntimeError::Protocol("a daemon starts on its environment's runtime"),
            })),
        }
    }

    /// Starts one Sandbox once with no binds; a failed launch keeps the
    /// acknowledged owner.
    pub fn launch(&self, request: LaunchRequest) -> Result<Sandbox, Box<LaunchFailure>> {
        self.launch_with_binds(request, Vec::new())
    }

    /// Starts one Sandbox once with exactly `binds` in its private root
    /// (#535 §6.3: a sqlite Store's [`Bind::store`]; none for a PostgreSQL
    /// Store). Only the namespaces backend binds. A host-process daemon
    /// shares the host's files, so it refuses a bind before any effect.
    pub fn launch_with_binds(
        &self,
        request: LaunchRequest,
        binds: Vec<Bind>,
    ) -> Result<Sandbox, Box<LaunchFailure>> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(_) if !binds.is_empty() => Err(Box::new(LaunchFailure {
                phase: LaunchPhase::Validate,
                instance: None,
                cause: RuntimeError::Unsupported(
                    "a host-process Sandbox shares the host's files and takes no bind",
                ),
            })),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(provider) => provider.launch(request).map(Sandbox::Process),
            #[cfg(target_os = "linux")]
            Self::Namespaces(provider) => provider
                .launch_with_binds(request, binds)
                .map(|sandbox| Sandbox::Namespaces(Box::new(sandbox))),
        }
    }

    /// Starts again, once, a namespaces environment that ended with its
    /// machine's worker, in the directory it had, with exactly `binds`
    /// (`lifecycle::revive`): its root's writable layer and home are kept.
    /// A process Sandbox is refused before any effect. A failed start keeps
    /// the acknowledged owner, for one stop and no delete.
    pub fn relaunch_with_binds(
        &self,
        request: LaunchRequest,
        binds: Vec<Bind>,
    ) -> Result<Sandbox, Box<LaunchFailure>> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(_) => {
                drop((request, binds));
                Err(Box::new(LaunchFailure {
                    phase: LaunchPhase::Validate,
                    instance: None,
                    cause: RuntimeError::Unsupported(
                        "only a namespaces Sandbox starts again in the directory it had",
                    ),
                }))
            }
            #[cfg(target_os = "linux")]
            Self::Namespaces(provider) => provider
                .relaunch_with_binds(request, binds)
                .map(|sandbox| Sandbox::Namespaces(Box::new(sandbox))),
        }
    }

    /// Reopen starts nothing and checks the recorded deployment or process identity.
    pub fn reopen(
        &self,
        id: ContainerId,
        record: &SandboxRecord,
    ) -> Result<Sandbox, Box<WireFailure>> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(provider) => provider.reopen(id, record).map(Sandbox::Process),
            #[cfg(target_os = "linux")]
            Self::Namespaces(provider) => provider
                .reopen(id, record)
                .map(|sandbox| Sandbox::Namespaces(Box::new(sandbox))),
        }
    }

    /// A known stopped record admits only the existing runtime's single Delete.
    pub fn reopen_stopped(
        &self,
        id: ContainerId,
        record: &SandboxRecord,
    ) -> Result<Sandbox, Box<WireFailure>> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(provider) => provider.reopen_stopped(id, record).map(Sandbox::Process),
            #[cfg(target_os = "linux")]
            Self::Namespaces(provider) => provider
                .reopen_stopped(id, record)
                .map(|sandbox| Sandbox::Namespaces(Box::new(sandbox))),
        }
    }
}

/// The launched owner of one Sandbox, on the runtime that started it.
#[derive(Debug)]
pub enum Sandbox {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Process(process::Sandbox),
    #[cfg(target_os = "linux")]
    Namespaces(Box<namespaces::Sandbox>),
}

impl Sandbox {
    /// The backend that launched it.
    pub fn backend(&self) -> Backend {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(_) => Backend::Process,
            #[cfg(target_os = "linux")]
            Self::Namespaces(_) => Backend::Namespaces,
        }
    }

    pub fn identity(&self) -> ContainerId {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(sandbox) => sandbox.identity(),
            #[cfg(target_os = "linux")]
            Self::Namespaces(sandbox) => sandbox.identity(),
        }
    }

    /// Whether the environment still runs: its folder (macOS) or its init
    /// stage (Linux); one gone is the stopped observation.
    pub fn live(&self) -> Result<(), Box<WireFailure>> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(sandbox) => sandbox.live(),
            #[cfg(target_os = "linux")]
            Self::Namespaces(sandbox) => sandbox.live(),
        }
    }

    /// One command to its end, its streams copied to the sinks as they arrive.
    pub fn run(
        &self,
        request: &ExecRequest,
        stdout: &mut (dyn Write + Send),
        stderr: &mut (dyn Write + Send),
    ) -> Result<ExecExit, Box<WireFailure>> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(sandbox) => sandbox.run(request, stdout, stderr),
            #[cfg(target_os = "linux")]
            Self::Namespaces(sandbox) => sandbox.run(request, stdout, stderr),
        }
    }

    /// [`Sandbox::run`] with an exec `slot`: the command's stop handle is
    /// told to it before its output is read (layerfs-project#113).
    pub fn run_in(
        &self,
        request: &ExecRequest,
        slot: ExecSlot<'_>,
        stdout: &mut (dyn Write + Send),
        stderr: &mut (dyn Write + Send),
    ) -> Result<ExecExit, Box<WireFailure>> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(sandbox) => sandbox.run_in(request, Some(slot), stdout, stderr),
            #[cfg(target_os = "linux")]
            Self::Namespaces(sandbox) => sandbox.run_in(request, Some(slot), stdout, stderr),
        }
    }

    /// The stop handle of command `exec` of Workspace `workspace` when it
    /// follows from the Sandbox and the ids alone (a namespaces Sandbox's
    /// command group); a host-process group is known only at its spawn.
    pub fn exec_stop(&self, workspace: &str, exec: &str) -> Option<Stop> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(_) => {
                let _ = (workspace, exec);
                None
            }
            #[cfg(target_os = "linux")]
            Self::Namespaces(sandbox) => sandbox.exec_stop(workspace, exec),
        }
    }

    /// Names a background process a command started in a session of its own,
    /// so it ends with the Sandbox.
    pub fn track(&self, pid: u32, start_time: u64) -> Result<(), Box<WireFailure>> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(sandbox) => sandbox.track(pid, start_time),
            // its cgroup owns every process the Sandbox started, whatever
            // session it left, so nothing needs naming
            #[cfg(target_os = "linux")]
            Self::Namespaces(sandbox) => sandbox.track(pid, start_time),
        }
    }

    /// Clears the Workspace mounts `points` (paths inside it) of a daemon
    /// that died in it. A namespaces Sandbox's are in its own mount
    /// namespace: the helper's `clear` stage detaches them there. A process
    /// environment's are in this kernel's mount table
    /// ([`Daemon::clear_mounts`]): nothing is done here.
    pub fn clear_mounts(&self, points: &[PathBuf]) -> Result<(), Box<WireFailure>> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(_) => {
                let _ = points;
                Ok(())
            }
            #[cfg(target_os = "linux")]
            Self::Namespaces(sandbox) => sandbox.clear_mounts(points),
        }
    }

    pub fn log_tail(&self, lines: u16, cap: usize) -> Result<Vec<u8>, Box<WireFailure>> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(sandbox) => sandbox.log_tail(lines, cap),
            #[cfg(target_os = "linux")]
            Self::Namespaces(sandbox) => sandbox.log_tail(lines, cap),
        }
    }

    pub fn inspect(&self) -> Result<SandboxInspection, Box<WireFailure>> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(sandbox) => {
                sandbox.reap();
                Ok(SandboxInspection {
                    identity: sandbox.identity(),
                    running: sandbox.live().is_ok(),
                    exit_code: None,
                    process_id: sandbox.process().map(|p| p.pid),
                    scratch_bytes: None,
                })
            }
            #[cfg(target_os = "linux")]
            Self::Namespaces(sandbox) => {
                sandbox.reap();
                Ok(SandboxInspection {
                    identity: sandbox.identity(),
                    running: sandbox.process().is_some_and(|p| p.alive()),
                    exit_code: None,
                    process_id: sandbox.process().map(|p| p.pid),
                    scratch_bytes: None,
                })
            }
        }
    }

    pub fn stop(&mut self, timeout_seconds: u16) -> Result<(), Box<WireFailure>> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(sandbox) => sandbox.stop(timeout_seconds),
            #[cfg(target_os = "linux")]
            Self::Namespaces(sandbox) => sandbox.stop(timeout_seconds),
        }
    }

    /// After a known stop, what it holds of this machine beside its
    /// directory (a namespaces Sandbox's cgroup), the directory kept.
    pub fn release(&mut self) -> Result<(), Box<WireFailure>> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(_) => Ok(()),
            #[cfg(target_os = "linux")]
            Self::Namespaces(sandbox) => sandbox.release(),
        }
    }

    pub fn delete(&mut self) -> Result<(), Box<WireFailure>> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(sandbox) => sandbox.delete(),
            #[cfg(target_os = "linux")]
            Self::Namespaces(sandbox) => sandbox.delete(),
        }
    }

    /// Its commands' `HOME`, as a command names it: a process Sandbox's
    /// [`Self::scratch_directory`], a namespaces one's
    /// [`crate::SANDBOX_HOME`], which is that directory in its root.
    pub fn home_directory(&self) -> String {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(_) => self.scratch_directory(),
            #[cfg(target_os = "linux")]
            Self::Namespaces(_) => crate::SANDBOX_HOME.to_owned(),
        }
    }

    /// Where its commands keep scratch files, as this host names it: the
    /// Sandbox's own directory, deleted with it.
    pub fn scratch_directory(&self) -> String {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(sandbox) => sandbox.tmp().display().to_string(),
            #[cfg(target_os = "linux")]
            Self::Namespaces(sandbox) => sandbox.tmp().display().to_string(),
        }
    }

    /// Physical facts for the binding's existing record format, when this is process.
    pub fn local_record(&self) -> Option<LocalRecord> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(sandbox) => sandbox.local_record(),
            #[cfg(target_os = "linux")]
            Self::Namespaces(_) => None,
        }
    }

    /// Persisted deployment facts for reopening this runtime instance.
    pub fn record(&self) -> Option<SandboxRecord> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(_) => self.local_record().map(SandboxRecord::Local),
            #[cfg(target_os = "linux")]
            Self::Namespaces(sandbox) => sandbox.record(),
        }
    }
}

/// One Store's daemon in a running environment, on the runtime that
/// started it: a process in the environment's folder `daemon/<store>`
/// (macOS), or that process inside the environment's namespaces (Linux).
#[derive(Debug)]
pub enum Daemon {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Process(process::Sandbox),
    #[cfg(target_os = "linux")]
    Namespaces(Box<namespaces::Daemon>),
}

impl Daemon {
    /// Clears the mount points `points` that the Workspace records of a
    /// daemon found dead name, before the next daemon of its Store starts.
    /// A process environment's mounts (`home`, its mount home: every macOS
    /// one, and the host environment on Linux) stay in this kernel's mount
    /// table until taken off, and the daemon's folder is not the
    /// environment's, so nothing else detaches them: on macOS each is
    /// forced off (`umount -f`), on Linux detached lazily (`fusermount3
    /// -uz`), and their folders in `home` are then removed. A namespaces
    /// Sandbox's (`None`) are in its own mount namespace, which this
    /// process does not enter: [`Sandbox::clear_mounts`] clears them.
    pub fn clear_mounts(points: &[PathBuf], home: Option<&std::path::Path>) -> std::io::Result<()> {
        let Some(home) = home else {
            return Ok(());
        };
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            process::host_os::mounts::clear(points, home)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (points, home);
            Ok(())
        }
    }

    /// Which of the mount points `points` are still in this kernel's mount
    /// table (a process environment's, which outlive their daemon), matched
    /// as [`Self::clear_mounts`] matches them: a point is never resolved
    /// or `stat`ed itself, which can block on a dead NFS mount.
    pub fn mounted(points: &[PathBuf]) -> std::io::Result<Vec<PathBuf>> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            process::host_os::mounts::mounted(points)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = points;
            Ok(Vec::new())
        }
    }

    /// Reopens recorded daemon `record` in its folder `directory` while
    /// that exact process runs; it starts nothing. `process`: a process
    /// daemon (every macOS one; on Linux the host environment's), else a
    /// namespaces one.
    pub fn reopen(
        directory: PathBuf,
        id: ContainerId,
        record: &LocalRecord,
        process: bool,
    ) -> Result<Self, Box<WireFailure>> {
        if process || cfg!(target_os = "macos") {
            let process = layerfs_os::process::LocalProcess {
                pid: record.pid,
                start: record.start_time,
                boot: record.boot,
            };
            let labels = record.labels.clone();
            return process::Sandbox::reopen(directory, id, process, record.port, labels)
                .map(Self::Process);
        }
        #[cfg(target_os = "linux")]
        {
            namespaces::Daemon::reopen(directory, id, record)
                .map(|daemon| Self::Namespaces(Box::new(daemon)))
        }
        #[cfg(not(target_os = "linux"))]
        unreachable!("only Linux runs a namespaces daemon")
    }

    /// Reopens recorded daemon `record` for an explicit crash stop only (no
    /// endpoint): on macOS a daemon already gone is admitted (its stop is
    /// then the stopped state), and a pid that now names another process is
    /// refused before anything is signalled; a namespaces one is
    /// [`Self::reopen`].
    pub fn reopen_for_stop(
        directory: PathBuf,
        id: ContainerId,
        record: &LocalRecord,
        process: bool,
    ) -> Result<Self, Box<WireFailure>> {
        if process || cfg!(target_os = "macos") {
            let process = layerfs_os::process::LocalProcess {
                pid: record.pid,
                start: record.start_time,
                boot: record.boot,
            };
            let labels = record.labels.clone();
            return process::Sandbox::reopen_for_stop(directory, id, process, record.port, labels)
                .map(Self::Process);
        }
        Self::reopen(directory, id, record, false)
    }

    /// Recorded daemon `record` found gone: only its one Delete is admitted.
    pub fn stopped(
        directory: PathBuf,
        id: ContainerId,
        record: &LocalRecord,
        process: bool,
    ) -> Self {
        if process || cfg!(target_os = "macos") {
            let process = layerfs_os::process::LocalProcess {
                pid: record.pid,
                start: record.start_time,
                boot: record.boot,
            };
            let labels = record.labels.clone();
            return Self::Process(process::Sandbox::stopped(
                directory,
                id,
                process,
                record.port,
                labels,
            ));
        }
        #[cfg(target_os = "linux")]
        {
            Self::Namespaces(Box::new(namespaces::Daemon::stopped(directory, id, record)))
        }
        #[cfg(not(target_os = "linux"))]
        unreachable!("only Linux runs a namespaces daemon")
    }

    pub fn identity(&self) -> ContainerId {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(daemon) => daemon.identity(),
            #[cfg(target_os = "linux")]
            Self::Namespaces(daemon) => daemon.identity(),
        }
    }

    /// Its folder, `daemon/<store>` in its environment's directory.
    pub fn directory(&self) -> &std::path::Path {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(daemon) => daemon.directory(),
            #[cfg(target_os = "linux")]
            Self::Namespaces(daemon) => daemon.directory(),
        }
    }

    pub fn endpoint(&self) -> Result<SocketAddr, Box<WireFailure>> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(daemon) => daemon.endpoint(),
            #[cfg(target_os = "linux")]
            Self::Namespaces(daemon) => daemon.endpoint(),
        }
    }

    /// Its process, once started.
    pub fn process(&self) -> Option<layerfs_os::process::LocalProcess> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(daemon) => daemon.process(),
            #[cfg(target_os = "linux")]
            Self::Namespaces(daemon) => daemon.process(),
        }
    }

    /// The facts its record keeps, for reopening this exact daemon later.
    pub fn local_record(&self) -> Option<LocalRecord> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(daemon) => daemon.local_record(),
            #[cfg(target_os = "linux")]
            Self::Namespaces(daemon) => daemon.local_record(),
        }
    }

    pub fn log_tail(&self, lines: u16, cap: usize) -> Result<Vec<u8>, Box<WireFailure>> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(daemon) => daemon.log_tail(lines, cap),
            #[cfg(target_os = "linux")]
            Self::Namespaces(daemon) => daemon.log_tail(lines, cap),
        }
    }

    pub fn stop(&mut self, timeout_seconds: u16) -> Result<(), Box<WireFailure>> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(daemon) => daemon.stop(timeout_seconds),
            #[cfg(target_os = "linux")]
            Self::Namespaces(daemon) => daemon.stop(timeout_seconds),
        }
    }

    pub fn delete(&mut self) -> Result<(), Box<WireFailure>> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Process(daemon) => daemon.delete(),
            #[cfg(target_os = "linux")]
            Self::Namespaces(daemon) => daemon.delete(),
        }
    }
}

/// A failed daemon start, with what it made for the caller to stop once.
pub struct DaemonFailure {
    pub phase: LaunchPhase,
    pub daemon: Option<Box<Daemon>>,
    pub cause: RuntimeError,
}

/// The caller retains the exact resource even when launch fails after creating it.
pub struct LaunchFailure {
    pub phase: LaunchPhase,
    pub instance: Option<Box<Sandbox>>,
    pub cause: RuntimeError,
}
impl fmt::Debug for LaunchFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LaunchFailure")
            .field("phase", &self.phase)
            .field("identity", &self.instance.as_ref().map(|i| i.identity()))
            .field("cause", &self.cause)
            .finish()
    }
}
