//! One Store's daemon start in a running environment (records layout 4):
//! one launch, one authenticated connection and the Store's installation,
//! the same for every backend.
use super::{connection::Startup, SandboxApi, SandboxCause, SandboxPhase};
use crate::internal::Control;
use crate::spawn::TEMPLATE;
use crate::{CommandIdentity, Daemon, LaunchRequest, ProviderLaunchOptions, Runtime, Sandbox};
use layerfs_protocol::daemon::DaemonStatus;
use layerfs_protocol::{
    duplex::{public_key, ChannelWork},
    provision::{daemon_setup::DaemonSetup, install::ControlError, manifest::StoreManifest},
};
use std::{
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
};

/// Runtime launch and private daemon authentication inputs.
#[derive(Clone)]
pub struct ProviderCreate {
    /// Runtime launch; configuration is encoded from setup after validation.
    pub launch: LaunchRequest,
    /// Explicit Normal daemon topology and Store selection.
    pub setup: DaemonSetup,
    /// The daemon's own folder, `daemon/<store>` in its environment's
    /// directory, on this host.
    pub directory: PathBuf,
    /// The Store file this host opens, for a sqlite Store: never inside the
    /// daemon's folder. None for a PostgreSQL Store.
    pub store_file: Option<PathBuf>,
    /// Controller secret; never printed or sent in argv/environment.
    pub controller_private: [u8; 32],
    /// Expected daemon public identity.
    pub daemon_peer: [u8; 32],
}
impl fmt::Debug for ProviderCreate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderCreate")
            .field("launch", &self.launch)
            .field("setup", &self.setup)
            .field("directory", &self.directory)
            .field("store_file", &self.store_file)
            .field("daemon_peer", &self.daemon_peer)
            .finish_non_exhaustive()
    }
}
/// Exact startup failure and all acknowledged ownership, without automatic cleanup.
pub struct ProviderFailure {
    /// Original private request.
    pub request: ProviderCreate,
    /// Last attempted stage.
    pub phase: SandboxPhase,
    /// Acknowledged daemon, including a partially launched one.
    pub runtime: Option<Box<Daemon>>,
    /// Authenticated channel when established.
    pub control: Option<Control>,
    /// Actual handshake work.
    pub handshake: ChannelWork,
    /// Last correlated startup observation.
    pub observed: Option<DaemonStatus>,
    /// Installation acknowledgement even when the following Hello fails.
    pub installed: Option<layerfs_project::store::Installed>,
    /// Original deciding cause.
    pub cause: SandboxCause,
}
impl fmt::Debug for ProviderFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderFailure")
            .field("phase", &self.phase)
            .field("runtime", &self.runtime.as_ref().map(|r| r.identity()))
            .field("cause", &self.cause)
            .finish_non_exhaustive()
    }
}
impl fmt::Display for ProviderFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "stopped {}: {}", self.phase.words(), self.cause)
    }
}
impl std::error::Error for ProviderFailure {}
/// A started daemon's owner and its original authenticated channel.
pub struct ProviderSandbox {
    /// Original private launch and daemon configuration inputs.
    pub request: ProviderCreate,
    /// Explicit daemon lifecycle owner.
    pub runtime: Box<Daemon>,
    /// Original correlated startup observation.
    pub startup: DaemonStatus,
    /// Actual handshake work.
    pub handshake: ChannelWork,
    /// Store installation acknowledgement, if installed by this create.
    pub installed: Option<layerfs_project::store::Installed>,
    pub control: Control,
    /// Command identity admitted for this Sandbox deployment.
    pub command_identity: CommandIdentity,
}
impl SandboxApi {
    /// Uses the deployment's selected runtime.
    pub fn with_runtime(runtime: Arc<Runtime>) -> Self {
        Self { runtime }
    }
    /// Starts one Store's daemon once in running environment `env`,
    /// authenticates to it, and for a sqlite Store that is not yet in it
    /// (`file`: the sealed Store and its manifest) installs it; then
    /// observes it ready. A PostgreSQL Store's daemon (#506) installs
    /// nothing: it dials the server its setup names.
    pub fn start_daemon(
        &self,
        env: &Sandbox,
        request: ProviderCreate,
        file: Option<(&layerfs_persistence::SealedStore, &StoreManifest)>,
    ) -> Result<ProviderSandbox, Box<ProviderFailure>> {
        let mut progress = Startup::new();
        let mut launched: Option<Box<Daemon>> = None;
        let mut installed = None;
        let result = (|| {
            checked(&request, file.map(|(_, manifest)| manifest))?;
            let mut launch = request.launch.clone();
            launch.daemon_config = request.setup.encode().map_err(SandboxCause::Setup)?;
            launched = Some(match self.runtime.start_daemon(env, launch) {
                Ok(owner) => Box::new(owner),
                Err(failure) => {
                    let crate::DaemonFailure {
                        phase,
                        daemon,
                        cause,
                    } = *failure;
                    progress.phase = match phase {
                        crate::LaunchPhase::Validate => SandboxPhase::Validate,
                        crate::LaunchPhase::Create => SandboxPhase::Create,
                        crate::LaunchPhase::Start => SandboxPhase::Start,
                        crate::LaunchPhase::Listener => SandboxPhase::Listener,
                    };
                    launched = daemon;
                    return Err(SandboxCause::Provider(Box::new(crate::LaunchFailure {
                        phase,
                        instance: None,
                        cause,
                    })));
                }
            });
            progress.phase = SandboxPhase::Endpoint;
            let endpoint = launched
                .as_ref()
                .expect("launched")
                .endpoint()
                .map_err(SandboxCause::Runtime)?;
            let mut status = progress.connect(
                endpoint,
                request.launch.startup_timeout,
                &request.controller_private,
                request.daemon_peer,
                request.setup.opens_existing(),
            )?;
            if let (Some((store, manifest)), false) = (file, request.setup.opens_existing()) {
                let mut phase = SandboxPhase::Install;
                let result = super::connection::install(
                    progress.control.as_mut().expect("authenticated"),
                    &mut status,
                    &mut installed,
                    &mut phase,
                    store,
                    manifest,
                );
                progress.phase = phase;
                progress.observed = Some(status.clone());
                result?;
            }
            Ok(status)
        })();
        match result {
            Ok(startup) => Ok(ProviderSandbox {
                request: request.clone(),
                runtime: launched.expect("launched"),
                startup,
                installed,
                handshake: progress.handshake,
                control: progress.control.expect("authenticated"),
                command_identity: CommandIdentity {
                    uid: request.setup.command_uid,
                    gid: request.setup.command_gid,
                },
            }),
            Err(cause) => Err(Box::new(ProviderFailure {
                request,
                phase: progress.phase,
                runtime: launched,
                control: progress.control,
                handshake: progress.handshake,
                observed: progress.observed,
                installed,
                cause,
            })),
        }
    }
}

/// What a daemon start checks before any effect: its parts are its own
/// ([`owns`]), its command identity is its setup's, its keys pair, and a
/// sqlite Store's selected install is the Store's own manifest; a
/// PostgreSQL Store's setup names no file.
fn checked(request: &ProviderCreate, manifest: Option<&StoreManifest>) -> Result<(), SandboxCause> {
    if !owns(request) {
        return Err(SandboxCause::Setup(ControlError(
            "provider local resource ownership",
        )));
    }
    let (ProviderLaunchOptions::Local {
        command_identity, ..
    }
    | ProviderLaunchOptions::Namespaces {
        command_identity, ..
    }) = &request.launch.options;
    if (command_identity.uid, command_identity.gid)
        != (request.setup.command_uid, request.setup.command_gid)
        || request.launch.startup_timeout.is_zero()
        || public_key(&request.controller_private).map_err(SandboxCause::Channel)?
            != request.setup.control_peer
        || public_key(&request.setup.private_key).map_err(SandboxCause::Channel)?
            != request.daemon_peer
    {
        return Err(SandboxCause::Setup(ControlError(
            "provider topology/identity",
        )));
    }
    match (&request.setup.store, manifest) {
        (
            layerfs_protocol::DaemonStore::Sqlite {
                install: Some(selected),
                ..
            },
            Some(manifest),
        ) => {
            let mut expected = manifest.clone();
            expected.daemon_sqlite = selected.daemon_sqlite.clone();
            if *selected != expected {
                return Err(SandboxCause::Setup(ControlError(
                    "selected existing Project",
                )));
            }
            Ok(())
        }
        (layerfs_protocol::DaemonStore::Postgres { .. }, None) => Ok(()),
        (layerfs_protocol::DaemonStore::Sqlite { .. }, Some(_)) => Ok(()),
        _ => Err(SandboxCause::Setup(ControlError(
            "a Store file with no volume, or a PostgreSQL Store with one",
        ))),
    }
}

/// Whether a daemon start's overlay, mounts, Store and address are its own
/// (records layout 4). A process daemon names its overlay in its own folder
/// and mounts in its environment's mount home (the launch's `mount_home`);
/// a namespaces one names its overlay as the Sandbox's root shows its folder
/// (under [`crate::SANDBOX_DAEMON`]) and mounts at [`crate::SANDBOX_MOUNTS`].
/// The Store file this host opens is never inside the daemon's folder, and
/// a namespaces daemon's sqlite Store is under [`crate::SANDBOX_STORE`].
fn owns(request: &ProviderCreate) -> bool {
    let directory = &request.directory;
    let store = request.store_file.as_deref();
    let (own, mounts_own) = match &request.launch.options {
        ProviderLaunchOptions::Namespaces { .. } => {
            let Some(environment) = directory.parent().and_then(Path::parent) else {
                return false;
            };
            let Ok(inside) = directory.strip_prefix(environment) else {
                return false;
            };
            let locator_inside = match &request.setup.store {
                layerfs_protocol::DaemonStore::Sqlite { locator, .. } => {
                    Path::new(locator).starts_with(crate::SANDBOX_STORE)
                }
                _ => true,
            };
            (
                Path::new(crate::SANDBOX_DAEMON).join(inside),
                Path::new(&request.setup.mounts) == Path::new(crate::SANDBOX_MOUNTS)
                    && locator_inside,
            )
        }
        ProviderLaunchOptions::Local { mount_home, .. } => (
            directory.clone(),
            mount_home
                .as_deref()
                .is_some_and(|home| Path::new(&request.setup.mounts) == home),
        ),
    };
    Path::new(&request.setup.overlay) == own.join(TEMPLATE)
        && mounts_own
        && !store.is_some_and(|store| store.starts_with(directory))
        && request.setup.listen == "127.0.0.1:0"
}
