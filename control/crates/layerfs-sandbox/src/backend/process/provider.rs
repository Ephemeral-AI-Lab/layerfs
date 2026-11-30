//! The process runtime as a concrete backend; no alternate process engine.
//! On Linux it serves only the built-in host environment; every other
//! local Sandbox there runs in namespaces.
use super::instance::handle::Sandbox;
use crate::spawn::{Local, LocalPhase};
use crate::{ContainerId, RuntimeError, WireFailure};
use crate::{
    LaunchFailure, LaunchPhase, LaunchRequest, LocalRecord, ProviderLaunchOptions, SandboxRecord,
};
use layerfs_os::process::LocalProcess;
use std::path::Path;

/// Process macOS processes with loopback NFS and the caller's identity.
#[derive(Clone, Debug)]
pub struct ProcessProvider {
    local: Local,
}
impl ProcessProvider {
    /// Selects `root`; nothing is launched.
    pub fn new(root: impl AsRef<Path>) -> Result<Self, RuntimeError> {
        Ok(Self {
            local: Local::process(root)?,
        })
    }
    pub fn paths(&self, name: &str) -> Result<crate::spawn::LocalPaths, RuntimeError> {
        self.local.clone().naming(name)?.paths()
    }
    /// Starts one environment once: its directory, scratch folder, daemon
    /// folder and the link to its mount home; no daemon (one per Store
    /// starts later, [`Self::start_daemon`]).
    pub fn launch(&self, request: LaunchRequest) -> Result<Sandbox, Box<LaunchFailure>> {
        let (local, mount_home) = self.checked(&self.local, &request)?;
        let Some(mount_home) = mount_home else {
            return Err(validate(RuntimeError::Protocol(
                "a process environment names its mount home",
            )));
        };
        local
            .create_environment(request.labels, &mount_home)
            .map_err(launch_failure)
    }
    /// Starts one daemon once in running environment `env`, in its folder
    /// `daemon/<store>` (`request.name`), mounting in the environment's
    /// mount home: no link of its own, so its stop detaches nothing of the
    /// other daemons' Workspaces.
    pub fn start_daemon(
        &self,
        env: &Sandbox,
        request: LaunchRequest,
    ) -> Result<Sandbox, Box<LaunchFailure>> {
        env.live().map_err(|failure| validate(failure.cause))?;
        let root = Local::process(env.directory().join("daemon")).map_err(validate)?;
        let (local, _) = self.checked(&root, &request)?;
        local
            .mount_home(None)
            .create(
                &request.daemon_executable,
                &request.daemon_config,
                request.startup_timeout,
                request.labels,
            )
            .map_err(launch_failure)
    }
    /// `request`'s local options checked against this user, and `root`
    /// named for it, with its environment and mount home.
    fn checked(
        &self,
        root: &Local,
        request: &LaunchRequest,
    ) -> Result<(Local, Option<std::path::PathBuf>), Box<LaunchFailure>> {
        let ProviderLaunchOptions::Local {
            command_identity,
            environment,
            mount_home,
        } = request.options.clone()
        else {
            return Err(validate(RuntimeError::Unsupported(
                "process provider requires local launch options",
            )));
        };
        command_identity.check().map_err(validate)?;
        if command_identity.uid != nix::unistd::Uid::effective().as_raw()
            || command_identity.gid != nix::unistd::Gid::effective().as_raw()
            || environment.iter().any(|(key, value)| {
                key.is_empty() || key.contains(['=', '\0']) || value.contains('\0') || key == "PATH"
            })
        {
            return Err(validate(RuntimeError::Protocol(
                "process command identity/environment",
            )));
        }
        let local = root
            .clone()
            .naming(&request.name)
            .map_err(validate)?
            .environment(environment)
            .mount_home(mount_home.clone());
        Ok((local, mount_home))
    }
    /// Reopens recorded environment `name` (folders only); it starts nothing.
    pub fn reopen_environment(
        &self,
        id: ContainerId,
        name: &str,
        labels: Vec<(String, String)>,
    ) -> Result<Sandbox, Box<WireFailure>> {
        let paths = self.paths(name).map_err(WireFailure::local)?;
        Sandbox::reopen_environment(paths.directory, id, labels)
    }
    pub fn reopen(
        &self,
        id: ContainerId,
        record: &SandboxRecord,
    ) -> Result<Sandbox, Box<WireFailure>> {
        let Some(record) = record.local() else {
            return Err(WireFailure::local(RuntimeError::Unsupported(
                "process provider requires a local record",
            )));
        };
        let paths = self.paths(&record.name).map_err(WireFailure::local)?;
        Sandbox::reopen(
            paths.directory,
            id,
            process(record),
            record.port,
            record.labels.clone(),
        )
    }
    pub fn reopen_stopped(
        &self,
        id: ContainerId,
        record: &SandboxRecord,
    ) -> Result<Sandbox, Box<WireFailure>> {
        let Some(record) = record.local() else {
            return Err(WireFailure::local(RuntimeError::Unsupported(
                "process provider requires a local record",
            )));
        };
        let paths = self.paths(&record.name).map_err(WireFailure::local)?;
        Ok(Sandbox::stopped(
            paths.directory,
            id,
            process(record),
            record.port,
            record.labels.clone(),
        ))
    }
}
/// A launch refused before any effect.
fn validate(cause: RuntimeError) -> Box<LaunchFailure> {
    Box::new(LaunchFailure {
        phase: LaunchPhase::Validate,
        instance: None,
        cause,
    })
}
/// A local create's failure as a launch's, with what it made.
fn launch_failure(failure: Box<crate::spawn::LocalCreateFailure>) -> Box<LaunchFailure> {
    Box::new(LaunchFailure {
        phase: match failure.phase {
            LocalPhase::Validate => LaunchPhase::Validate,
            LocalPhase::Create => LaunchPhase::Create,
            LocalPhase::Start => LaunchPhase::Start,
            LocalPhase::Listener => LaunchPhase::Listener,
        },
        instance: failure
            .sandbox
            .map(|sandbox| Box::new(crate::Sandbox::Process(sandbox))),
        cause: failure.cause,
    })
}
fn process(record: &LocalRecord) -> LocalProcess {
    LocalProcess {
        pid: record.pid,
        start: record.start_time,
        boot: record.boot,
    }
}
