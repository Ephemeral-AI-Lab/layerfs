//! One Store's daemon in a running namespaces Sandbox (records layout 4):
//! its folder `daemon/<store>/` in the Sandbox directory (its setup, overlay
//! template and log), which the Sandbox's root shows at
//! `/layerfs/daemon/daemon/<store>`, and one run of the helper's `daemon`
//! stage. That stage joins the Sandbox's cgroup leaf, enters the inner init
//! stage's mount, PID and IPC namespaces (not its network: the daemon keeps
//! the machine's, as before), starts `layerfs-daemon` there and prints its
//! host process id; the daemon is then a child of the inner stage, which
//! reaps it, so its end ends only it. Then the wait for its listener line.
//! Nothing is retried, and a failure returns what it made so the caller
//! can stop and delete it once.
use super::handle::Sandbox;
use crate::spawn::{listener, search_path::search_path, LocalPaths};
use crate::{ContainerId, LocalRecord, RuntimeError, WireFailure};
use layerfs_os::process::LocalProcess;
use nix::fcntl::OFlag;
use nix::sys::signal::Signal;
use std::{
    fs::{self, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    net::{Ipv4Addr, SocketAddr},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// Pause between two looks at a stopping daemon.
const PAUSE: Duration = Duration::from_millis(20);
/// Wait for a killed daemon to be gone.
const KILL_WAIT: Duration = Duration::from_secs(5);

/// One daemon of a namespaces Sandbox.
#[derive(Debug)]
pub struct Daemon {
    id: ContainerId,
    paths: LocalPaths,
    labels: Vec<(String, String)>,
    process: Option<LocalProcess>,
    port: u16,
    stop_attempted: bool,
    stopped: bool,
    delete_attempted: bool,
}

/// A failed daemon start: what it made (its folder, and its process once
/// started), for the caller to stop and delete once.
#[derive(Debug)]
pub(crate) struct DaemonCreateFailure {
    pub(crate) phase: crate::LaunchPhase,
    pub(crate) daemon: Option<Daemon>,
    pub(crate) cause: RuntimeError,
}

/// The daemon's folder as the Sandbox's root names it.
fn guest(environment: &Path, path: &Path) -> Result<PathBuf, RuntimeError> {
    path.strip_prefix(environment)
        .map(|inside| Path::new(crate::SANDBOX_DAEMON).join(inside))
        .map_err(|_| RuntimeError::Protocol("namespaces daemon path"))
}

/// Reclaims the folder `paths` of a daemon whose start ended before its
/// record was saved (its caller crashed): the caller starts one only when
/// no record names a daemon of that Store, under the Sandbox's guard. A
/// daemon of that start still running is found by what the folder holds,
/// its setup: a process of the Sandbox's cgroup leaf whose command line
/// has `--config` and that setup's path inside the root. It is stopped
/// (TERM, 5 s, KILL), then the folder is removed. One still there after
/// KILL refuses the start, and the folder stays.
fn reclaim_unrecorded(env: &Sandbox, paths: &LocalPaths) -> Result<(), RuntimeError> {
    let config = guest(env.directory(), &paths.config)?;
    let procs = fs::read_to_string(super::cgroup::leaf(&env.cgroup).join("cgroup.procs"))?;
    let named = |pid: &str| {
        let line = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let args: Vec<&[u8]> = line.split(|b| *b == 0).collect();
        let config = config.as_os_str().as_encoded_bytes();
        args.windows(2)
            .any(|pair| pair[0] == b"--config" && pair[1] == config)
    };
    let mut found = Vec::new();
    for pid in procs.lines().map(str::trim) {
        let observed = pid.parse().ok().map(LocalProcess::observe);
        let Some(Ok(process)) = observed else {
            continue;
        };
        // Observe first, then re-read the command line and confirm that this
        // exact observation still lives. A pid reused during discovery is not
        // the daemon and is never signalled.
        if named(pid) && process.alive() {
            found.push(process);
        }
    }
    if found.len() > 1 {
        return Err(RuntimeError::Protocol(
            "multiple unrecorded daemon processes name one setup; none was signalled or deleted",
        ));
    }
    let found = if found.is_empty() {
        vec![None]
    } else {
        found.into_iter().map(Some).collect()
    };
    for process in found {
        let daemon = Daemon {
            id: env.identity(),
            paths: paths.clone(),
            labels: Vec::new(),
            process,
            port: 0,
            stop_attempted: false,
            stopped: false,
            delete_attempted: false,
        };
        crate::lifecycle::destroy::destroy(
            crate::lifecycle::destroy::Target::Unrecorded {
                daemon: Box::new(crate::Daemon::Namespaces(Box::new(daemon))),
            },
            crate::lifecycle::destroy::Runtime::Stop(5),
            &[],
        )
        .map_err(|error| RuntimeError::Io(io::Error::other(error.message)))?;
    }
    Ok(())
}

impl Daemon {
    /// Starts the daemon of `request` (its `name` is the Store's) once in
    /// running Sandbox `env`: its folder, its 0600 setup, one helper run that
    /// starts it inside the Sandbox, then the wait for its listener line.
    pub(crate) fn start(
        env: &Sandbox,
        request: &crate::LaunchRequest,
    ) -> Result<Self, Box<DaemonCreateFailure>> {
        let fail = |phase, daemon, cause| {
            Box::new(DaemonCreateFailure {
                phase,
                daemon,
                cause,
            })
        };
        use crate::LaunchPhase::{Create, Listener, Start, Validate};
        let checked = (|| {
            env.live().map_err(|failure| failure.cause)?;
            let inner = env.inner().ok_or(RuntimeError::Protocol(
                "the Sandbox names no inner init stage",
            ))?;
            if !inner.alive() {
                return Err(RuntimeError::Protocol(
                    "the Sandbox's inner init stage is gone",
                ));
            }
            let config = &request.daemon_config;
            if config.is_empty() || config.len() > 8192 || request.startup_timeout.is_zero() {
                return Err(RuntimeError::Protocol(
                    "namespaces daemon setup/startup wait",
                ));
            }
            let paths = LocalPaths::daemon(env.directory(), &request.name)?;
            match fs::symlink_metadata(&paths.directory) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok((inner, paths)),
                Err(error) => Err(error.into()),
                // an earlier start that ended before its record was saved
                Ok(_) => {
                    reclaim_unrecorded(env, &paths)?;
                    Ok((inner, paths))
                }
            }
        })();
        let (inner, paths) = checked.map_err(|cause| fail(Validate, None, cause))?;
        let id = ContainerId::random().map_err(|cause| fail(Validate, None, cause))?;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&paths.directory)
            .map_err(|error| fail(Create, None, error.into()))?;
        let mut daemon = Self {
            id,
            paths: paths.clone(),
            labels: request.labels.clone(),
            process: None,
            port: 0,
            stop_attempted: false,
            stopped: false,
            delete_attempted: false,
        };
        let prepared = (|| -> Result<(PathBuf, fs::File), RuntimeError> {
            for file in [&paths.config, &paths.overlay] {
                let parent = file
                    .parent()
                    .ok_or(RuntimeError::Protocol("namespaces daemon path"))?;
                fs::DirBuilder::new().mode(0o700).create(parent)?;
            }
            let private = |path: &Path| {
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC).bits())
                    .open(path)
            };
            private(&paths.config)?.write_all(&request.daemon_config)?;
            let log = private(&paths.log)?;
            Ok((guest(env.directory(), &paths.config)?, log))
        })();
        let (config, log) = match prepared {
            Ok(prepared) => prepared,
            Err(cause) => return Err(fail(Create, Some(daemon), cause)),
        };
        let ran = Command::new(env.helper())
            .arg("daemon")
            .arg("--spec")
            .arg(env.spec())
            .arg("--inner")
            .arg(format!("{}:{}", inner.pid, inner.start))
            .arg("--config")
            .arg(&config)
            .arg("--log")
            .arg(&paths.log)
            .env_clear()
            .env("PATH", search_path())
            .current_dir(env.directory())
            .stdin(Stdio::null())
            .stderr(log)
            .output();
        let output = match ran {
            Ok(output) => output,
            Err(error) => return Err(fail(Start, Some(daemon), error.into())),
        };
        let pid = std::str::from_utf8(&output.stdout)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok());
        let Some(pid) = pid.filter(|_| output.status.success()) else {
            let cause = RuntimeError::Protocol("the helper's daemon stage started no daemon");
            return Err(fail(Start, Some(daemon), cause));
        };
        match LocalProcess::observe(pid) {
            Ok(process) => daemon.process = Some(process),
            Err(error) => return Err(fail(Start, Some(daemon), error.into())),
        }
        let process = daemon.process;
        match listener::await_listener(&paths.log, request.startup_timeout, &|| {
            process.is_some_and(LocalProcess::alive)
        }) {
            Ok(port) => {
                daemon.port = port;
                Ok(daemon)
            }
            Err(cause) => Err(fail(Listener, Some(daemon), cause)),
        }
    }

    /// Reopens recorded daemon `record` of Store folder `directory` whose
    /// process still runs; it starts nothing.
    pub(crate) fn reopen(
        directory: PathBuf,
        id: ContainerId,
        record: &LocalRecord,
    ) -> Result<Self, Box<WireFailure>> {
        let daemon = Self::recorded(directory, id, record);
        if !daemon.paths.directory.is_absolute() || daemon.port == 0 {
            return Err(daemon.invalid("saved namespaces daemon"));
        }
        daemon.endpoint()?;
        Ok(daemon)
    }

    /// A recorded daemon found gone: only its one Delete is admitted.
    pub(crate) fn stopped(directory: PathBuf, id: ContainerId, record: &LocalRecord) -> Self {
        let mut daemon = Self::recorded(directory, id, record);
        daemon.stop_attempted = true;
        daemon.stopped = true;
        daemon
    }

    fn recorded(directory: PathBuf, id: ContainerId, record: &LocalRecord) -> Self {
        Self {
            id,
            paths: LocalPaths::at(directory),
            labels: record.labels.clone(),
            process: Some(LocalProcess {
                pid: record.pid,
                start: record.start_time,
                boot: record.boot,
            }),
            port: record.port,
            stop_attempted: false,
            stopped: false,
            delete_attempted: false,
        }
    }

    /// Its identity: random at start, recorded.
    pub fn identity(&self) -> ContainerId {
        self.id
    }

    /// Its folder, `daemon/<store>` in its Sandbox's directory.
    pub fn directory(&self) -> &Path {
        &self.paths.directory
    }

    /// Its process, once started.
    pub fn process(&self) -> Option<LocalProcess> {
        self.process
    }

    /// The facts its record keeps, for reopening this exact daemon later.
    pub fn local_record(&self) -> Option<LocalRecord> {
        let process = self.process?;
        Some(LocalRecord {
            name: self.paths.directory.file_name()?.to_str()?.to_owned(),
            pid: process.pid,
            start_time: process.start,
            boot: process.boot,
            port: self.port,
            labels: self.labels.clone(),
        })
    }

    /// Its recorded endpoint, used for operations only. Exact-process
    /// evidence, never this address, decides whether it is gone.
    pub fn endpoint(&self) -> Result<SocketAddr, Box<WireFailure>> {
        if self.process.is_none() {
            return Err(self.invalid("running endpoint admission"));
        }
        if self.port == 0 || self.stop_attempted || self.delete_attempted {
            return Err(self.invalid("running endpoint admission"));
        }
        Ok(SocketAddr::from((Ipv4Addr::LOCALHOST, self.port)))
    }

    /// Stops it once: TERM, up to `seconds` for it to end, then KILL. Its
    /// Workspaces' mounts are in the Sandbox's own mount namespace and end
    /// with it; its Sandbox's inner stage reaps it.
    pub fn stop(&mut self, seconds: u16) -> Result<(), Box<WireFailure>> {
        if self.stop_attempted || self.delete_attempted {
            return Err(self.invalid("original namespaces daemon Stop admission"));
        }
        self.stop_attempted = true;
        if let Some(process) = self.process {
            for (signal, wait) in [
                (Signal::SIGTERM, Duration::from_secs(u64::from(seconds))),
                (Signal::SIGKILL, KILL_WAIT),
            ] {
                if !process.alive() {
                    break;
                }
                process.signal(signal).map_err(|error| self.io(error))?;
                let deadline = Instant::now() + wait;
                layerfs_os::process::wait_while(deadline, PAUSE, || process.alive());
            }
            if process.alive() {
                return Err(self.invalid("namespaces daemon still runs after KILL"));
            }
        }
        self.stopped = true;
        Ok(())
    }

    /// Deletes its folder once, after a known stop.
    pub fn delete(&mut self) -> Result<(), Box<WireFailure>> {
        if self.delete_attempted || (self.process.is_some() && !self.stopped) {
            return Err(self.invalid("original namespaces daemon Delete admission"));
        }
        self.delete_attempted = true;
        if self.process.is_some_and(LocalProcess::alive) {
            return Err(self.invalid("namespaces daemon runs again; nothing was deleted"));
        }
        match fs::remove_dir_all(&self.paths.directory) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(self.io(error)),
        }
    }

    /// Its log's last `lines` lines, keeping only the final `cap` bytes.
    pub fn log_tail(&self, lines: u16, cap: usize) -> Result<Vec<u8>, Box<WireFailure>> {
        let read = || -> io::Result<Vec<u8>> {
            let mut file = OpenOptions::new()
                .read(true)
                .custom_flags(OFlag::O_NOFOLLOW.bits())
                .open(&self.paths.log)?;
            let length = file.metadata()?.len();
            let window = (cap as u64).saturating_mul(4).max(64 * 1024);
            file.seek(SeekFrom::Start(length.saturating_sub(window)))?;
            let mut bytes = Vec::new();
            file.take(window).read_to_end(&mut bytes)?;
            Ok(bytes)
        };
        let bytes = read().map_err(|error| self.io(error))?;
        let body = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
        let start = (body.iter().enumerate().rev())
            .filter(|(_, b)| **b == b'\n')
            .nth(usize::from(lines).saturating_sub(1))
            .map_or(0, |(i, _)| i + 1);
        let tail = &bytes[start..];
        Ok(tail[tail.len().saturating_sub(cap)..].to_vec())
    }

    fn invalid(&self, message: &'static str) -> Box<WireFailure> {
        self.failure(RuntimeError::Protocol(message))
    }

    fn io(&self, error: io::Error) -> Box<WireFailure> {
        self.failure(RuntimeError::Io(error))
    }

    fn failure(&self, cause: RuntimeError) -> Box<WireFailure> {
        Box::new(WireFailure {
            attempted: false,
            sent_bytes: 0,
            request_header_bytes: 0,
            sent_body_bytes: 0,
            pending_request: Default::default(),
            status: None,
            cause,
            fence_error: None,
            observed_container: None,
            requested_container: Some(self.id),
        })
    }
}

impl Sandbox {
    /// Forces off, in this running Sandbox's mount namespace, the Workspace
    /// mounts `points` (paths inside it) a dead daemon left, which also
    /// frees a killed one still waiting on them: one run of the helper's
    /// `clear` stage. A Sandbox whose inner stage is gone took its mounts
    /// with it: nothing is run.
    pub fn clear_mounts(&self, points: &[PathBuf]) -> Result<(), Box<WireFailure>> {
        let local = |cause| WireFailure::local(cause);
        let Some(inner) = self.inner().filter(|inner| inner.alive()) else {
            return Ok(());
        };
        if points.is_empty() {
            return Ok(());
        }
        let ran = Command::new(self.helper())
            .arg("clear")
            .arg("--inner")
            .arg(format!("{}:{}", inner.pid, inner.start))
            .args(points)
            .env_clear()
            .env("PATH", search_path())
            .current_dir(self.directory())
            .stdin(Stdio::null())
            .output()
            .map_err(|error| local(RuntimeError::Io(error)))?;
        if ran.status.success() {
            return Ok(());
        }
        let said = String::from_utf8_lossy(&ran.stderr);
        Err(local(RuntimeError::Io(io::Error::other(format!(
            "the helper's clear stage: {}",
            said.trim()
        )))))
    }
}
