//! One local Sandbox environment or one of its daemons (records layout 4):
//! an environment is its directory alone (its commands' scratch folder,
//! process groups and the link to its mount home), and each daemon is a
//! process in a folder of its own below it, `daemon/<store>`. Both are
//! this type, with their exact attempts. No Drop cleanup or replay, as for a container; a Drop only
//! reaps a daemon this process started that has already exited. A stop
//! returns only once a daemon this process started is reaped, so it never
//! stays a zombie of this process.
use super::groups;
use crate::backend::process::host_os as os;
use crate::spawn::LOG;
use crate::LocalRecord;
use crate::{ContainerId, RuntimeError, WireFailure};
use layerfs_os::process::LocalProcess;
use nix::sys::signal::Signal;
use std::{
    fs::{self, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    net::{Ipv4Addr, SocketAddr},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::Child,
    sync::Mutex,
    time::{Duration, Instant},
};

/// Pause between two looks at a stopping process.
const PAUSE: Duration = Duration::from_millis(20);
/// Wait for a killed process to be gone.
const KILL_WAIT: Duration = Duration::from_secs(5);

/// One acknowledged local Sandbox directory and, once started, its daemon.
#[derive(Debug)]
pub struct Sandbox {
    pub(super) id: ContainerId,
    pub(super) directory: PathBuf,
    pub(super) labels: Vec<(String, String)>,
    pub(crate) process: Option<LocalProcess>,
    pub(crate) port: u16,
    /// The daemon this process started, kept so its exit is reaped here and
    /// it does not stay a zombie of this process. `None` after a reopen.
    pub(crate) child: Mutex<Option<Child>>,
    pub(super) stop_attempted: bool,
    pub(super) stopped: bool,
    /// An environment: folders only, no daemon of its own.
    pub(super) environment: bool,
    /// Its process groups were killed and found empty (by its stop).
    pub(super) ended: bool,
    pub(super) delete_attempted: bool,
    pub(super) deleted: bool,
}

impl Sandbox {
    /// A directory made by a start that has not spawned its daemon yet.
    pub(crate) fn unstarted(
        id: ContainerId,
        directory: PathBuf,
        labels: Vec<(String, String)>,
    ) -> Self {
        Self {
            id,
            directory,
            labels,
            process: None,
            port: 0,
            child: Mutex::new(None),
            stop_attempted: false,
            stopped: false,
            environment: false,
            ended: false,
            delete_attempted: false,
            deleted: false,
        }
    }
    /// Reopens a recorded Sandbox whose daemon still runs: the same process
    /// (id and start time) and its loopback port. It starts nothing.
    pub fn reopen(
        directory: PathBuf,
        id: ContainerId,
        process: LocalProcess,
        port: u16,
        labels: Vec<(String, String)>,
    ) -> Result<Self, Box<WireFailure>> {
        let mut owner = Self::unstarted(id, directory, labels);
        owner.process = Some(process);
        owner.port = port;
        if !owner.directory.is_absolute() || port == 0 {
            return Err(owner.invalid("saved local Sandbox"));
        }
        owner.endpoint()?;
        Ok(owner)
    }
    /// Reopens a recorded environment: its directory, which must still be
    /// there. It starts nothing; it has no daemon of its own.
    pub fn reopen_environment(
        directory: PathBuf,
        id: ContainerId,
        labels: Vec<(String, String)>,
    ) -> Result<Self, Box<WireFailure>> {
        let mut owner = Self::unstarted(id, directory, labels);
        owner.environment = true;
        if !owner.directory.is_absolute() {
            return Err(owner.invalid("saved local Sandbox"));
        }
        owner.live()?;
        Ok(owner)
    }
    /// Whether it is an environment (folders only).
    pub fn is_environment(&self) -> bool {
        self.environment
    }
    /// An environment while its directory is there and it was not stopped;
    /// a daemon while its process runs ([`Self::endpoint`]). One whose
    /// directory is gone is the stopped observation.
    pub fn live(&self) -> Result<(), Box<WireFailure>> {
        if !self.environment {
            return self.endpoint().map(drop);
        }
        if self.stop_attempted || self.delete_attempted {
            return Err(self.invalid("running environment admission"));
        }
        if !self.directory.is_dir() {
            let mut failure = self.invalid(crate::runtime::STOPPED);
            failure.observed_container = Some(self.id);
            return Err(failure);
        }
        Ok(())
    }
    /// Reopen only for an explicit crash stop, including a daemon already gone.
    /// No endpoint or daemon RPC is needed. Stop still matches pid, start and boot.
    pub fn reopen_for_stop(
        directory: PathBuf,
        id: ContainerId,
        process: LocalProcess,
        port: u16,
        labels: Vec<(String, String)>,
    ) -> Result<Self, Box<WireFailure>> {
        let mut owner = Self::unstarted(id, directory, labels);
        owner.process = Some(process);
        owner.port = port;
        if !owner.directory.is_absolute() || port == 0 {
            return Err(owner.invalid("saved local Sandbox"));
        }
        if process.boot.is_none() {
            return Err(owner.invalid("saved local daemon has no boot identity; mounts retained"));
        }
        if let Ok(current) = LocalProcess::observe(process.pid) {
            if current.alive() && !process.alive() {
                return Err(owner.invalid(crate::runtime::IDENTITY_CHANGED));
            }
        }
        Ok(owner)
    }
    /// A recorded Sandbox that [`Self::reopen`] found stopped
    /// ([`WireFailure::container_stopped`]): only its one Delete is admitted.
    pub fn stopped(
        directory: PathBuf,
        id: ContainerId,
        process: LocalProcess,
        port: u16,
        labels: Vec<(String, String)>,
    ) -> Self {
        let mut owner = Self::unstarted(id, directory, labels);
        owner.process = Some(process);
        owner.port = port;
        owner.stop_attempted = true;
        owner.stopped = true;
        owner
    }
    /// Its identity: random at create, recorded, never an Engine's.
    pub fn identity(&self) -> ContainerId {
        self.id
    }
    /// Its private directory (setup, overlay, its mount home link, daemon log).
    pub fn directory(&self) -> &Path {
        &self.directory
    }
    /// Its commands' scratch directory (1777), deleted with it.
    pub fn tmp(&self) -> PathBuf {
        self.directory.join("tmp")
    }
    /// Its daemon process, once started.
    pub fn process(&self) -> Option<LocalProcess> {
        self.process
    }
    /// The loopback port its daemon listens on, once observed.
    pub fn port(&self) -> u16 {
        self.port
    }
    /// The labels it was created with, kept in its record.
    pub fn labels(&self) -> &[(String, String)] {
        &self.labels
    }
    /// The facts its record keeps, for reopening this exact Sandbox later.
    pub fn local_record(&self) -> Option<LocalRecord> {
        let process = self.process()?;
        Some(LocalRecord {
            name: self.directory().file_name()?.to_str()?.to_owned(),
            pid: process.pid,
            start_time: process.start,
            boot: process.boot,
            port: self.port(),
            labels: self.labels().to_vec(),
        })
    }
    /// The daemon's recorded endpoint, used for operations only. Exact-process
    /// evidence, never this address, decides whether it is gone. One this process started and
    /// has reaped exited: the stopped observation
    /// ([`WireFailure::container_stopped`]).
    pub fn endpoint(&self) -> Result<SocketAddr, Box<WireFailure>> {
        if self.environment {
            return Err(self.invalid("an environment has no daemon endpoint"));
        }
        if self.process.is_none() {
            return Err(self.invalid("running endpoint admission"));
        }
        if self.port == 0 || self.stop_attempted || self.delete_attempted {
            return Err(self.invalid("running endpoint admission"));
        }
        let started = lock_child(&self.child).is_some();
        if started && self.reap() {
            let mut failure = self.invalid(crate::runtime::STOPPED);
            failure.observed_container = Some(self.id);
            return Err(failure);
        }
        Ok(SocketAddr::from((Ipv4Addr::LOCALHOST, self.port)))
    }
    /// Detaches its mounts while the daemon can still answer, then stops
    /// the daemon once: TERM, up to `seconds` for it to end, then
    /// KILL (a daemon this process started has ended once reaped); then
    /// KILL to every process group of its commands and its daemon, as a
    /// container's end kills what ran in it. A daemon already gone is the
    /// same stopped state. Crash teardown, not a graceful filesystem drain.
    pub fn stop(&mut self, seconds: u16) -> Result<(), Box<WireFailure>> {
        self.stop_leader(seconds)?;
        self.end_groups()
    }

    /// Recorded host reclaim must clear the dead daemon's FUSE mounts
    /// before Delete waits for its blocked children.
    pub(crate) fn stop_leader(&mut self, seconds: u16) -> Result<(), Box<WireFailure>> {
        if self.stop_attempted || self.delete_attempted {
            return Err(self.invalid("original local Stop admission"));
        }
        self.stop_attempted = true;
        // A live NFS server can finish client writeback during detach. A
        // failed detach does not prevent crash teardown; Delete retains its
        // existing checked detach before removing anything through a mount.
        if let Err(error) = os::mounts::detach(&self.directory) {
            eprintln!("local Stop detach {}: {error}", self.directory.display());
        }
        if let Some(process) = self.process {
            self.end(
                process,
                Signal::SIGTERM,
                Duration::from_secs(u64::from(seconds)),
            )?;
            if !self.gone(process) {
                self.end(process, Signal::SIGKILL, KILL_WAIT)?;
            }
            if process.alive() {
                return Err(self.invalid("local daemon still runs after KILL"));
            }
        }
        self.stopped = true;
        Ok(())
    }

    fn end_groups(&mut self) -> Result<(), Box<WireFailure>> {
        if !self.ended {
            groups::end(&self.directory, self.process, KILL_WAIT)
                .map_err(|error| self.io(error))?;
            self.ended = true;
        }
        Ok(())
    }
    /// Deletes its directory once, after a known stop: any process left in
    /// its groups is killed first (when its stop did not run here, as for a
    /// daemon found stopped), and any mount its daemon left is detached, so
    /// nothing writes into it or is removed through a mount. The shared
    /// Store is outside it and never touched.
    pub fn delete(&mut self) -> Result<(), Box<WireFailure>> {
        if self.delete_attempted || (self.process.is_some() && !self.stopped) {
            return Err(self.invalid("original local Delete admission; known stop required"));
        }
        self.delete_attempted = true;
        self.reap();
        if self.process.is_some_and(LocalProcess::alive) {
            return Err(self.invalid("local daemon runs again; nothing was deleted"));
        }
        self.end_groups()?;
        os::mounts::detach(&self.directory).map_err(|error| self.io(error))?;
        match fs::remove_dir_all(&self.directory) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(self.io(error)),
        }
        self.deleted = true;
        Ok(())
    }
    /// The daemon output's last `lines` lines, keeping only the final `cap`
    /// bytes. Read-only and never retried.
    pub fn log_tail(&self, lines: u16, cap: usize) -> Result<Vec<u8>, Box<WireFailure>> {
        if self.delete_attempted {
            return Err(self.invalid("log read before Delete"));
        }
        let read = || -> io::Result<Vec<u8>> {
            let mut file = OpenOptions::new()
                .read(true)
                .custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits())
                .open(self.directory.join(LOG))?;
            let length = file.metadata()?.len();
            // a line is rarely longer than this; the window bounds the read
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
    /// Names the process group `pid` leads or is about to lead: a process
    /// started at `start` by a command of this Sandbox in a session of its
    /// own (the SDK's `setsid` background process), so it ends with the
    /// Sandbox too. One already gone needs nothing.
    pub fn track(&self, pid: u32, start: u64) -> Result<(), Box<WireFailure>> {
        match LocalProcess::observe(pid) {
            Ok(process) if process.start == start && process.alive() => {
                groups::name(&self.directory, process).map_err(|error| self.io(error))
            }
            _ => Ok(()),
        }
    }
    /// Reaps the daemon this process started, if it exited. True when no
    /// daemon this process started is left unreaped.
    pub(crate) fn reap(&self) -> bool {
        let mut child = self.child.lock().unwrap_or_else(|error| error.into_inner());
        let Some(started) = child.as_mut() else {
            return true;
        };
        let reaped = matches!(started.try_wait(), Ok(Some(_)));
        if reaped {
            *child = None;
        }
        reaped
    }
    /// The daemon has ended and, if this process started it, is reaped. Its
    /// main thread can end (a zombie id, so not alive) while its other
    /// threads still run and it cannot be reaped yet: not gone.
    fn gone(&self, process: LocalProcess) -> bool {
        self.reap() && !process.alive()
    }
    /// Sends `signal` once and waits up to `wait` for the process to be gone.
    /// A KILL also goes to the daemon this process started and has not
    /// reaped: its id cannot be reused until reaped, so it is still the one
    /// started, though its main thread may have ended already.
    fn end(
        &self,
        process: LocalProcess,
        signal: Signal,
        wait: Duration,
    ) -> Result<(), Box<WireFailure>> {
        process.signal(signal).map_err(|error| self.io(error))?;
        if signal == Signal::SIGKILL {
            let mut child = self.child.lock().unwrap_or_else(|error| error.into_inner());
            if let Some(started) = child.as_mut() {
                let _ = started.kill();
            }
        }
        let deadline = Instant::now() + wait;
        layerfs_os::process::wait_while(deadline, PAUSE, || !self.gone(process));
        Ok(())
    }
    pub(super) fn invalid(&self, message: &'static str) -> Box<WireFailure> {
        self.failure(RuntimeError::Protocol(message))
    }
    pub(super) fn io(&self, error: io::Error) -> Box<WireFailure> {
        self.failure(RuntimeError::Io(error))
    }
    pub(super) fn failure(&self, cause: RuntimeError) -> Box<WireFailure> {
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

/// The daemon this process started, under its lock (whole after a holder's
/// panic).
fn lock_child(child: &Mutex<Option<Child>>) -> std::sync::MutexGuard<'_, Option<Child>> {
    child.lock().unwrap_or_else(|error| error.into_inner())
}

impl Drop for Sandbox {
    /// A daemon this process started and that has exited is reaped, so a
    /// Sandbox dropped on any path leaves no zombie of it. A running daemon
    /// is left alone: stopping it is [`Sandbox::stop`]'s, once.
    fn drop(&mut self) {
        self.reap();
    }
}
