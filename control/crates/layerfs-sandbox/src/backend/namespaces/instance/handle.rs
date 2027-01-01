//! One namespace Sandbox environment (records layout 4): its directory, the
//! init stages that own its namespaces (the outer one, which commands
//! enter, and the inner one, PID 1, which each daemon start enters and
//! which reaps every daemon), its cgroup and its exact attempts. Its
//! daemons are `instance::daemon`. Nothing is retried and no
//! Drop cleans up; a Drop only reaps an init process this process started
//! that has already exited, so it never stays a zombie of this process.
use super::{
    super::{linux::host_checks, rootfs::ImageRoot},
    cgroup,
    paths::Paths,
};
use crate::spawn::search_path::search_path;
use crate::spawn::Teardown;
use crate::{ContainerId, RuntimeError, WireFailure};
use crate::{LocalRecord, NamespaceRecord, SandboxRecord};
use layerfs_os::process::{LocalProcess, Retained};
use std::{
    fs, io,
    path::Path,
    process::{Child, Command, Stdio},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

/// Pause between two looks at a killed init process.
const PAUSE: Duration = Duration::from_millis(20);
/// Wait for the group's processes to be gone after `cgroup.kill`.
const KILL_WAIT: Duration = Duration::from_secs(5);
/// How long the group's killed processes get to end by themselves before the
/// Workspace mounts they may wait on are forced off.
const FREE_AFTER: Duration = Duration::from_millis(200);
/// Helpers of a `free` stage that outlasted the wait, reaped later.
static FREEING: LazyLock<Retained> = LazyLock::new(Retained::default);

/// One acknowledged namespace Sandbox: the init stage of its namespaces, its
/// listener and the cgroup that owns everything it started.
#[derive(Debug)]
pub struct Sandbox {
    pub(super) id: ContainerId,
    pub(super) paths: Paths,
    pub(super) cgroup: std::path::PathBuf,
    pub(super) labels: Vec<(String, String)>,
    /// The helper executable this backend's stages run.
    pub(super) helper: std::path::PathBuf,
    /// The unpacked image its root is an overlay of, and its digest.
    pub(super) image: ImageRoot,
    /// The init stage this process started, kept so its exit is reaped here.
    /// `None` after a reopen.
    pub(super) child: Mutex<Option<Child>>,
    pub(super) init: Option<LocalProcess>,
    /// The inner init stage, PID 1 of its namespaces: what a daemon start
    /// enters. Read from the ready file at create, or from its record.
    pub(super) inner: Option<LocalProcess>,
    /// Its network, `<host end> <guest address>/31`: read from the file its
    /// init stage wrote, or from its record after a reopen.
    pub(super) network: Option<String>,
    teardown: Teardown,
}

impl Sandbox {
    /// The owner a start returns once its init stage is spawned and its
    /// cgroup exists; its inner stage follows, once ready.
    pub(super) fn unstarted(
        id: ContainerId,
        paths: Paths,
        cgroup: std::path::PathBuf,
        labels: Vec<(String, String)>,
        helper: std::path::PathBuf,
        image: ImageRoot,
    ) -> Self {
        Self {
            id,
            paths,
            cgroup,
            labels,
            helper,
            image,
            child: Mutex::new(None),
            init: None,
            inner: None,
            network: None,
            teardown: Teardown::Open,
        }
    }

    /// Reconstruct the original owner once. A confirmed stop only admits
    /// cleanup. Otherwise verify the running init, cgroup and private network.
    pub(crate) fn restore(
        id: ContainerId,
        paths: Paths,
        image: ImageRoot,
        record: &NamespaceRecord,
        stopped: bool,
    ) -> Result<Self, Box<WireFailure>> {
        let local = record.local();
        let init = local.process();
        let helper = paths.helper.clone();
        let mut owner = Self::unstarted(
            id,
            paths,
            cgroup::path(&id),
            local.labels.clone(),
            helper,
            image,
        );
        owner.init = Some(init);
        owner.inner = record.inner.map(|(pid, start)| LocalProcess {
            pid,
            start,
            boot: init.boot,
        });
        owner.network = record.network.clone();
        if stopped {
            owner.teardown = Teardown::Stopped;
            return Ok(owner);
        }
        if !owner.paths.local.directory.is_absolute() {
            return Err(owner.invalid("saved namespaces Sandbox"));
        }
        let grouped = host_checks::in_cgroup(init.pid, &cgroup::leaf(&owner.cgroup));
        let private = crate::network::private(init.pid).unwrap_or(false);
        if !init.alive() || !grouped || !private {
            return Err(WireFailure::stopped(owner.id));
        }
        owner.live()?;
        Ok(owner)
    }

    /// Its identity: random at create, recorded, never an Engine's.
    pub fn identity(&self) -> ContainerId {
        self.id
    }

    /// Its private directory (setup, executable, overlay, writable layer,
    /// log), which its root shows at [`crate::SANDBOX_DAEMON`].
    pub fn directory(&self) -> &Path {
        &self.paths.local.directory
    }

    /// Its commands' scratch directory (1777), deleted with it, as this host
    /// names it; its commands name it [`crate::SANDBOX_HOME`].
    pub fn tmp(&self) -> std::path::PathBuf {
        self.paths.local.tmp.clone()
    }

    /// Its init stage process, once started.
    pub fn process(&self) -> Option<LocalProcess> {
        self.init
    }

    /// Its inner init stage, PID 1 of its namespaces, once ready.
    pub fn inner(&self) -> Option<LocalProcess> {
        self.inner
    }

    /// The helper it runs (its own copy).
    pub(crate) fn helper(&self) -> &Path {
        &self.helper
    }

    /// Its init stages' spec.
    pub(crate) fn spec(&self) -> &Path {
        &self.paths.spec
    }

    /// Its network, `<host end> <guest address>/31`, once started.
    pub fn network(&self) -> Option<&str> {
        self.network.as_deref()
    }

    /// The labels it was created with, kept in its record.
    pub fn labels(&self) -> &[(String, String)] {
        &self.labels
    }

    /// The image its root is an overlay of.
    pub fn image(&self) -> &ImageRoot {
        &self.image
    }

    /// The facts its record keeps, for reopening this exact Sandbox later.
    pub fn local_record(&self) -> Option<LocalRecord> {
        LocalRecord::capture(self.directory(), self.process()?, 0, &self.labels)
    }

    /// Its record, naming this backend so another one never reopens it, and
    /// the image digest so a reopen finds the same root again.
    pub fn record(&self) -> Option<SandboxRecord> {
        let local = self.local_record()?;
        Some(SandboxRecord::Namespaces(NamespaceRecord {
            local,
            image: self.image.image().clone(),
            network: self.network.clone(),
            inner: self.inner.map(|inner| (inner.pid, inner.start)),
        }))
    }

    /// Whether it still runs: its init stage alive. A Sandbox whose init
    /// stage exited (crash, kill) is the stopped observation
    /// ([`WireFailure::container_stopped`]): its Workspaces went with it.
    pub fn live(&self) -> Result<(), Box<WireFailure>> {
        let Some(init) = self.init else {
            return Err(self.invalid("running Sandbox admission"));
        };
        if self.teardown != Teardown::Open {
            return Err(self.invalid("running Sandbox admission"));
        }
        self.reap();
        if !init.alive() {
            return Err(WireFailure::stopped(self.id));
        }
        Ok(())
    }

    /// Ends the Sandbox once: one write to `cgroup.kill` asks the kernel to
    /// `SIGKILL` every process of its group, descendants and commands
    /// included, and no graceful drain exists to wait for. A Sandbox whose
    /// init stage already ended is the same stopped state.
    pub fn stop(&mut self, timeout_seconds: u16) -> Result<(), Box<WireFailure>> {
        if self.teardown != Teardown::Open {
            return Err(self.invalid("original namespaces Stop admission"));
        }
        self.teardown = Teardown::StopAttempted;
        self.end_group(timeout_seconds)?;
        self.teardown = Teardown::Stopped;
        Ok(())
    }

    /// Ends every process of the Sandbox's group, once, and waits until
    /// nothing of it runs: one `cgroup.kill` write, then the group's count
    /// (or a group already gone). A `stop` uses it; so do [`Sandbox::delete`]
    /// and [`Sandbox::release`], because a Sandbox found stopped (its init
    /// stage ended alone) never took `stop` and its group can still hold its
    /// inner stage, its daemons and their commands (F3). Without it,
    /// `cgroup::remove` refuses the running group and `sandbox remove` can
    /// never reclaim the Sandbox. What still runs after [`FREE_AFTER`] may
    /// wait in the kernel on a killed daemon's Workspace mount, which no
    /// signal ends: [`Sandbox::free`] starts once, inside the same wait.
    fn end_group(&mut self, timeout_seconds: u16) -> Result<(), Box<WireFailure>> {
        match cgroup::kill(&self.cgroup) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(self.io(error)),
        }
        crate::lifecycle::destroy::stage("destroy:AfterCgroupKill");
        let wait = Duration::from_secs(u64::from(timeout_seconds)).max(KILL_WAIT);
        let killed = Instant::now();
        let (mut asked, mut freeing) = (false, None);
        let ended = loop {
            self.reap();
            if self.init.is_none_or(|init| !init.alive()) {
                match cgroup::populated(&self.cgroup) {
                    Ok(0) => break Ok(()),
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => break Ok(()),
                    Err(error) => break Err(self.io(error)),
                }
            }
            if killed.elapsed() >= wait {
                break Err(
                    self.invalid("a process of the namespaces Sandbox runs after cgroup.kill")
                );
            }
            if !asked && killed.elapsed() >= FREE_AFTER {
                asked = true;
                freeing = self.free();
            }
            std::thread::sleep(PAUSE);
        };
        if let Some(mut helper) = freeing {
            if !matches!(helper.try_wait(), Ok(Some(_))) {
                FREEING.retain(helper);
            }
        }
        ended?;
        crate::lifecycle::destroy::stage("destroy:AfterKillProven");
        Ok(())
    }

    /// Starts one run of the helper's `free` stage, which ends the FUSE
    /// connections the group's killed processes wait on. It says its own
    /// failure on this process's stderr; the caller's wait then says what
    /// still runs.
    fn free(&self) -> Option<Child> {
        Command::new(self.helper())
            .arg("free")
            .arg(&self.cgroup)
            .env_clear()
            .env("PATH", search_path())
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .map_err(|error| eprintln!("layerfs: starting the helper's free stage: {error}"))
            .ok()
    }

    /// Deletes its cgroup and its directory once, after a known stop: a
    /// group that still holds a process is refused, so nothing is reported
    /// gone while it runs. The private root it made is a mount of the
    /// Sandbox's own namespaces and is gone with them. The shared Store is
    /// outside the directory and is never touched.
    pub fn delete(&mut self) -> Result<(), Box<WireFailure>> {
        if !self.teardown.can_delete(self.init.is_some()) {
            return Err(self.invalid("original namespaces Delete admission; known stop required"));
        }
        self.teardown = Teardown::DeleteAttempted;
        self.remove_group()?;
        match fs::remove_dir_all(self.directory()) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(self.io(error)),
        }
        // the private root holds nothing once its namespaces ended
        match fs::remove_dir(&self.paths.root) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(self.io(error)),
        }
        Ok(())
    }

    /// Removes its cgroup once, after a known stop, keeping its directory
    /// and private root. A group that still holds a process is refused.
    pub fn release(&mut self) -> Result<(), Box<WireFailure>> {
        if !self.teardown.can_delete(self.init.is_some()) {
            return Err(self.invalid("namespaces cgroup release admission; known stop required"));
        }
        self.remove_group()
    }

    fn remove_group(&mut self) -> Result<(), Box<WireFailure>> {
        // After cgroup.kill, init can lose its network namespace before it
        // exits. Reopen then sees a stopped Sandbox. Wait for that exact
        // process to be gone before touching its remaining group or files.
        if let Some(init) = self.init {
            layerfs_os::process::wait_while(Instant::now() + KILL_WAIT, PAUSE, || !init.gone());
            if !init.gone() {
                return Err(
                    self.invalid("namespaces Sandbox init may still run; its cgroup is kept")
                );
            }
        }
        self.reap();
        // A stopped reopen can still have descendants. A completed Stop
        // already emptied the group and needs no second cgroup.kill.
        if !matches!(cgroup::populated(&self.cgroup), Ok(0)) {
            self.end_group(0)?;
        }
        cgroup::remove(&self.cgroup).map_err(|error| self.io(error))
    }

    /// Its init stages' output's last `lines` lines, keeping only the final
    /// `cap` bytes. Read-only and never retried.
    pub fn log_tail(&self, lines: u16, cap: usize) -> Result<Vec<u8>, Box<WireFailure>> {
        if self.teardown == Teardown::DeleteAttempted {
            return Err(self.invalid("log read before Delete"));
        }
        crate::spawn::log_tail(&self.paths.local.log, lines, cap).map_err(|error| self.io(error))
    }

    /// Nothing to name: `cgroup.kill` owns every process the Sandbox started,
    /// including one a command left in a session of its own.
    pub fn track(&self, _pid: u32, _start_time: u64) -> Result<(), Box<WireFailure>> {
        Ok(())
    }

    /// Reaps the init stage this process started, if it exited. True when no
    /// init stage this process started is left unreaped.
    pub(crate) fn reap(&self) -> bool {
        crate::spawn::reap(&self.child)
    }

    pub(super) fn invalid(&self, message: &'static str) -> Box<WireFailure> {
        self.failure(RuntimeError::Protocol(message))
    }

    pub(super) fn io(&self, error: io::Error) -> Box<WireFailure> {
        self.failure(RuntimeError::Io(error))
    }

    pub(super) fn failure(&self, cause: RuntimeError) -> Box<WireFailure> {
        WireFailure::requested(self.id, cause)
    }
}

impl Drop for Sandbox {
    /// An init stage this process started and that has exited is reaped, so a
    /// Sandbox dropped on any path leaves no zombie of it. A running one is
    /// left alone: ending it is [`Sandbox::stop`]'s, once.
    fn drop(&mut self) {
        self.reap();
    }
}
