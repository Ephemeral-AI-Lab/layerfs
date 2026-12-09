//! Native and namespaces Sandboxes (`deploy.sandbox` `native` on macOS or
//! `namespaces` on Linux, LAYERFS_SANDBOX), records layout 4: a Sandbox is
//! an environment bound to no project ([`start`]) and each Store's daemon
//! in it a process on this kernel ([`start_daemon`], started by the first
//! mount from that Store, `route::place`). Native isolates nothing beyond
//! the caller's own sandbox; namespaces adds Linux namespaces and a cgroup.
//! On Linux the process runtime runs only the built-in host environment
//! (host mode): its daemon mounts with FUSE as this user (`fuse-user`) and
//! gets the namespaces daemon's allocator limits.
//!
//! Each Sandbox gets a directory `<deploy.localDir>/<prefix><name>` (the
//! side's run root, `paths::run_root`, beside the image cache the
//! namespaces backend keeps there), and each of its daemons a folder
//! `daemon/<store>` in it holding its setup, overlay template and log. A
//! process daemon opens its Store where this process opens it
//! (`storePath`); a namespaces root binds the side root's `store/` folder
//! at `SANDBOX_STORE` when the environment starts (D1), and its daemons name
//! their folder and Store as that root shows them (`SANDBOX_DAEMON`,
//! `SANDBOX_STORE`). A daemon listens on 127.0.0.1 only. macOS serves
//! loopback NFS as this user; Linux namespaces keep the root FUSE daemon and
//! nonroot commands (501:20) from #402. Start, failure and reclaim: one
//! attempt, `Unknown` while the outcome is open, and a failed start's
//! daemon stopped and its folder deleted, each once.
use crate::lifecycle::registry::{SandboxState, ENVIRONMENTS, SANDBOXES};
use crate::lifecycle::serve::OpenedStore;
use crate::route::machine::{Deploy, Host};
use crate::{CommandIdentity, Daemon, Runtime, Sandbox};
use crate::{LaunchRequest, ProviderLaunchOptions};
use crate::{ProviderCreate, SandboxApi};
use layerfs_home::lock::mutex::lock;
use layerfs_home::reply::outcome::{failed, refused};
use layerfs_home::reply::values::required;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_protocol::{DaemonStore, KernelRoute};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

/// What a start reads from the deployment before any effect: a namespaces
/// Sandbox requires root (a process one, the host environment's on Linux,
/// runs as this user); the runtime over `deploy.localDir` and the daemon
/// executable.
fn deployed(
    host: &Host,
) -> Result<(Runtime, crate::backend::select::Backend, PathBuf), SdkRefusal> {
    let deploy = host
        .deploy()
        .ok_or_else(|| refused("InvalidInput", "missing `deploy`"))?;
    let backend = crate::backend::select::backend(deploy)?;
    let namespaces = backend == crate::backend::select::Backend::Namespaces;
    if cfg!(target_os = "linux") && namespaces && crate::record::discovery::user().0 != 0 {
        return Err(refused(
            "Unsupported",
            "LAYERFS_SANDBOX=namespaces on Linux needs root for FUSE and commands as uid 501, gid 20; run inside the VM or CI box that isolates it",
        ));
    }
    let root = deploy.local_dir.as_deref().ok_or_else(|| {
        refused(
            "InvalidInput",
            "deploy.localDir is not configured; a native Sandbox needs it (the machine's run root)",
        )
    })?;
    let runtime = native_runtime(root, backend)
        .map_err(|error| refused("InvalidInput", format!("deploy.localDir {root}: {error}")))?;
    let executable = PathBuf::from(required(deploy.daemon.as_deref(), "daemon")?);
    Ok((runtime, backend, executable))
}

/// The command identity of a Sandbox on `backend`: macOS uses the caller;
/// Linux keeps #402's separate nonroot identity.
fn command_identity(backend: crate::backend::select::Backend) -> CommandIdentity {
    match backend {
        crate::backend::select::Backend::HostProcess => {
            let (uid, gid) = crate::record::discovery::user();
            CommandIdentity { uid, gid }
        }
        crate::backend::select::Backend::Namespaces => CommandIdentity { uid: 501, gid: 20 },
    }
}

/// Starts the environment of the Sandbox the call names, in its folder
/// `directory` (under its guard): its run directory, and for namespaces
/// its root (binding the side root's `store/` folder, D1) and init
/// stages, observed ready; no daemon. Then its record (`environment`,
/// with `platform`, which `create` checked, and `place`). A start whose
/// record cannot be written is stopped and its directory deleted.
pub fn start(
    (host, platform, place): (&Host, &str, Option<&(String, String)>),
    directory: &Path,
) -> Result<Arc<Sandbox>, SdkRefusal> {
    let id = host.sandbox()?;
    let sandbox_name = crate::lifecycle::serve::sandbox_name(host.deploy(), id)?;
    let (runtime, identity, request, binds) = launch_of(host, directory, &sandbox_name)?;
    let started = runtime
        .launch_with_binds(request, binds)
        .map_err(|failure| {
            let crate::LaunchFailure {
                phase,
                instance,
                cause,
            } = *failure;
            let unavailable = matches!(cause, crate::RuntimeError::Unavailable(_));
            let mut refusal = abandon_environment(
                id,
                format!("Sandbox {id} did not start: it stopped at {phase:?}: {cause}"),
                instance,
            );
            if unavailable && refusal.code == "Failed" {
                refusal.code = "Unavailable".to_owned();
            }
            refusal
        })?;
    let recorded = (|| {
        let own = self::directory(host.deploy(), id, &sandbox_name, None)?;
        mark_owner(&own, directory)?;
        crate::record::discovery::save_environment(
            directory,
            &started,
            (id, &sandbox_name, identity),
            (host, platform, place),
        )
    })();
    if let Err(refusal) = recorded {
        return Err(abandon_environment(
            id,
            format!(
                "Sandbox {id} did not start: its records could not be written: {}",
                refusal.message
            ),
            Some(Box::new(started)),
        ));
    }
    let started = Arc::new(started);
    lock(&ENVIRONMENTS)?.insert(directory.to_owned(), started.clone());
    Ok(started)
}

/// What starts the environment of the Sandbox the call names, in its
/// folder `directory`, under runtime name `name`: the runtime, its
/// commands' identity, the launch request and the binds (the side root's
/// `store/` folder for namespaces, D1). The same for its first start and
/// for a revive ([`restart`]).
fn launch_of(
    host: &Host,
    directory: &Path,
    name: &str,
) -> Result<(Runtime, CommandIdentity, LaunchRequest, Vec<crate::Bind>), SdkRefusal> {
    let (runtime, backend, executable) = deployed(host)?;
    let id = host.sandbox()?;
    let identity = command_identity(backend);
    let mount_home = match backend {
        crate::backend::select::Backend::HostProcess => Some(directory.join("workspaces")),
        crate::backend::select::Backend::Namespaces => None,
    };
    let binds = match backend {
        crate::backend::select::Backend::Namespaces => {
            // the side root's `store/` folder, made if no Store is there yet
            let stores = host.home.join("store");
            std::fs::create_dir_all(&stores).map_err(failed)?;
            vec![crate::Bind::stores(&stores).map_err(failed)?]
        }
        crate::backend::select::Backend::HostProcess => Vec::new(),
    };
    let request = LaunchRequest {
        name: name.to_owned(),
        daemon_executable: executable,
        daemon_config: Vec::new(),
        labels: crate::lifecycle::serve::labels(id),
        startup_timeout: crate::lifecycle::serve::STARTUP,
        options: commands_environment(host, launch_options(backend, identity, host, mount_home)?)?,
    };
    Ok((runtime, identity, request, binds))
}

/// Starts again, once, the ended environment of the Sandbox the call
/// names, in its run folder `name` (`lifecycle::revive`): its root's
/// writable layer, home and daemons' folders kept. A start that fails is
/// stopped and its cgroup removed, never deleted, and refused `Failed`;
/// nothing is retried.
#[cfg(target_os = "linux")]
pub(crate) fn restart(
    host: &Host,
    directory: &Path,
    name: &str,
) -> Result<(Sandbox, CommandIdentity), SdkRefusal> {
    let id = host.sandbox()?;
    let (runtime, identity, request, binds) = launch_of(host, directory, name)?;
    let started = runtime
        .relaunch_with_binds(request, binds)
        .map_err(|failure| {
            let crate::LaunchFailure {
                phase,
                instance,
                cause,
            } = *failure;
            let mut message = format!(
            "Sandbox {id} did not start again: it stopped at {phase:?}: {cause}; its run folder, \
             root and home are kept"
        );
            let ended =
                instance.map(|mut sandbox| sandbox.stop(1).and_then(|()| sandbox.release()));
            if let Some(Err(error)) = ended {
                message.push_str(&format!("; what it started could not be stopped: {error}"));
            }
            refused("Failed", message)
        })?;
    Ok((started, identity))
}

/// How long a host daemon stays with no bound Workspace before it ends
/// itself (H-5): 60 s. `LAYERFS_TEST_HOST_IDLE_MS` (hidden, for tests
/// only) shortens it; a value that is not a nonzero number is ignored.
pub const HOST_IDLE_MS: u32 = 60_000;

fn host_idle_ms() -> u32 {
    std::env::var("LAYERFS_TEST_HOST_IDLE_MS")
        .ok()
        .and_then(|text| text.parse().ok())
        .filter(|ms| *ms > 0)
        .unwrap_or(HOST_IDLE_MS)
}

/// Starts the daemon of the call's Store (`host.store`, opened as `store`)
/// in running environment `env` of the Sandbox the call names, holding at
/// most `workspaces` Workspaces (K): its folder `daemon/<store>` and
/// daemon on the Store, its first control connection, then its records in
/// the Sandbox's folder. Called by `route::place` under the Sandbox
/// folder's guard, when no daemon of that Store runs there.
pub fn start_daemon(
    host: &Host,
    env: Arc<Sandbox>,
    store: OpenedStore,
    workspaces: u32,
) -> Result<Arc<SandboxState>, SdkRefusal> {
    let (runtime, backend, executable) = deployed(host)?;
    let id = host.sandbox()?;
    let directory = crate::record::discovery::sandbox_dir(host)?;
    let environment = crate::record::discovery::started(&directory)?.ok_or_else(|| {
        refused(
            "NoSuchSandbox",
            format!("no Sandbox {id} runs on this machine"),
        )
    })?;
    // the environment's own recorded name: a home made before c2 keeps its
    // 8-hex folder (#980)
    let sandbox_name = crate::record::reopen::environment_name(host, id, &environment)?;
    let env_dir = runtime
        .native_paths(&sandbox_name)
        .map_err(failed)?
        .directory;
    let paths = crate::spawn::LocalPaths::daemon(&env_dir, &host.store).map_err(failed)?;
    let path_text = |path: &Path| {
        path.to_str()
            .map(str::to_owned)
            .ok_or_else(|| refused("InvalidInput", "deploy.localDir must be UTF-8"))
    };
    let namespaces = backend == crate::backend::select::Backend::Namespaces;
    let controller = layerfs_protocol::duplex::generate_keypair().map_err(failed)?;
    let daemon = layerfs_protocol::duplex::generate_keypair().map_err(failed)?;
    // a process daemon: loopback NFS on macOS; on Linux (the host
    // environment) FUSE as this user through the setuid `fusermount3`
    let route = match backend {
        crate::backend::select::Backend::HostProcess if cfg!(target_os = "linux") => {
            KernelRoute::FuseUser
        }
        crate::backend::select::Backend::HostProcess => KernelRoute::Nfs,
        _ => KernelRoute::Fuse,
    };
    let (file, daemon_store, store_file) = match store {
        OpenedStore::File(file) => {
            let (project, installed) = *file;
            let machine_store = match host.store_path.as_deref() {
                Some(path) if Path::new(path).is_absolute() => PathBuf::from(path),
                _ => {
                    return Err(refused(
                        "InvalidInput",
                        "a local Sandbox's daemon opens the client's storePath (LAYERFS_STORE_PATH), an absolute path",
                    ))
                }
            };
            // the Store's path in the daemon's filesystem: this one for a
            // process; a namespaces root shows the side root's `store/`
            // folder at `SANDBOX_STORE`
            let locator = match machine_store.parent().and_then(Path::parent) {
                Some(stores) if namespaces => path_text(
                    &Path::new(crate::SANDBOX_STORE)
                        .join(machine_store.strip_prefix(stores).map_err(failed)?),
                )?,
                _ => path_text(&machine_store)?,
            };
            let mut existing = project.manifest.clone();
            existing.daemon_sqlite = installed.daemon_sqlite.clone();
            existing.locator = locator.clone();
            (
                Some((project, installed, locator.clone())),
                DaemonStore::Sqlite {
                    locator,
                    install: Some(existing),
                },
                Some(machine_store),
            )
        }
        OpenedStore::Postgres(selected) => (None, *selected, None),
    };
    let mut setup =
        crate::lifecycle::serve::setup(daemon.private, controller.public, daemon_store, route);
    setup.limits.namespaces = workspaces;
    let identity = command_identity(backend);
    (setup.command_uid, setup.command_gid) = (identity.uid, identity.gid);
    // a namespaces daemon names its folder as its Sandbox's root shows it
    setup.overlay = match paths.overlay.strip_prefix(&env_dir) {
        Ok(overlay) if namespaces => path_text(&Path::new(crate::SANDBOX_DAEMON).join(overlay))?,
        _ => path_text(&paths.overlay)?,
    };
    // every daemon of a Sandbox mounts in its one mount home: a process
    // daemon in the home's `sandbox/<name>/workspaces` (#846), a namespaces
    // one at `/layerfs/workspaces` in the Sandbox's own root
    let mount_home = (!namespaces).then(|| directory.join("workspaces"));
    setup.mounts = match &mount_home {
        Some(home) => path_text(home)?,
        None => crate::SANDBOX_MOUNTS.to_owned(),
    };
    // a host daemon ends itself once idle (H-5), under the guard placement
    // and mount hold
    if id == layerfs_home::names::HOST_ENVIRONMENT {
        let guard = directory.join(layerfs_store::data::project::record::discovery::TURN);
        setup.idle_exit = Some(layerfs_protocol::provision::daemon_setup::IdleExit {
            after_ms: host_idle_ms(),
            guard: path_text(&guard)?,
        });
    }
    setup.encode().map_err(failed)?;
    let api = SandboxApi::with_runtime(Arc::new(runtime));
    let options = launch_options(backend, identity, host, mount_home)?;
    let pg_host = match &setup.store {
        DaemonStore::Postgres { url, .. } => Some(
            layerfs_machine::table::postgresql_url::url_hosts(url)
                .map(|hosts| hosts.join(","))
                .unwrap_or_default(),
        ),
        DaemonStore::Sqlite { .. } => None,
    };
    let request = ProviderCreate {
        launch: LaunchRequest {
            name: host.store.clone(),
            daemon_executable: executable.clone(),
            daemon_config: Vec::new(),
            labels: crate::lifecycle::serve::daemon_labels(id, &host.store),
            startup_timeout: crate::lifecycle::serve::STARTUP,
            options,
        },
        setup,
        directory: paths.directory.clone(),
        store_file,
        controller_private: controller.private,
        daemon_peer: daemon.public,
    };
    let manifest = file.as_ref().map(|(project, _, locator)| {
        let mut manifest = project.manifest.clone();
        manifest.locator = locator.clone();
        manifest
    });
    let selected = file
        .as_ref()
        .zip(manifest.as_ref())
        .map(|((project, _, _), manifest)| (&project.store, manifest));
    let created = api.start_daemon(&env, request, selected);
    let created = created.map_err(|mut failure| {
        drop(failure.control.take());
        let pg = pg_host
            .as_deref()
            .filter(|_| failure.phase == crate::SandboxPhase::Listener)
            .map(|pg_host| (pg_host, host.store.as_str(), host.reach_hint.as_deref()));
        abandon(
            id,
            format!(
                "the daemon of Store {} in Sandbox {id} did not start: it stopped {}: {}",
                host.store,
                failure.phase.words(),
                failure.cause
            ),
            failure.runtime.take(),
            &executable,
            pg,
        )
    })?;
    let instance = created.startup.instance;
    let (started, control, identity) = crate::internal::split_provider(created);
    let endpoint = match started.endpoint() {
        Ok(endpoint) => endpoint,
        Err(error) => {
            drop(control);
            return Err(abandon(
                id,
                format!(
                    "the daemon of Store {} in Sandbox {id} did not start: its address could not be read: {error}",
                    host.store
                ),
                Some(started),
                &executable,
                None,
            ));
        }
    };
    let dial = crate::route::daemon::channel::pool::Dial {
        endpoint,
        secret: controller.private,
        peer: daemon.public,
        instance,
    };
    let state = SandboxState {
        id: id.to_owned(),
        store: host.store.clone(),
        name: sandbox_name,
        directory: directory.clone(),
        runtime: Some(env),
        daemon: Some(started),
        workspaces,
        identity,
        controls: crate::route::daemon::channel::pool::Controls::new(control, dial),
        mounts: Default::default(),
    };
    let recorded = crate::record::discovery::save_daemon(
        &state,
        (
            environment.platform().unwrap_or_default(),
            environment.image().unwrap_or_default(),
        ),
        (controller.private, daemon.public, instance),
    );
    if let Err(refusal) = recorded {
        // The daemon runs and is this start's own: it is stopped and its
        // folder deleted like any failed start's, and the records written
        // so far are removed.
        let SandboxState { daemon, .. } = state;
        let _ = crate::record::discovery::forget_daemon(&directory, &host.store);
        return Err(abandon(
            id,
            format!(
                "the daemon of Store {} in Sandbox {id} did not start: its records could not be written: {}",
                host.store, refusal.message
            ),
            daemon,
            &executable,
            None,
        ));
    }
    let state = Arc::new(state);
    lock(&SANDBOXES)?.insert((directory, host.store.clone()), state.clone());
    Ok(state)
}

/// The local runtime this host offers, over `root`: macOS loopback NFS as
/// this user; on Linux namespaces with a root FUSE daemon, or the process
/// runtime for the built-in host environment (host mode), a FUSE daemon as
/// this user.
#[cfg(target_os = "macos")]
fn native_runtime(
    root: &str,
    _: crate::backend::select::Backend,
) -> Result<Runtime, crate::RuntimeError> {
    crate::process::ProcessProvider::new(root).map(Runtime::Process)
}

#[cfg(target_os = "linux")]
fn native_runtime(
    root: &str,
    backend: crate::backend::select::Backend,
) -> Result<Runtime, crate::RuntimeError> {
    match backend {
        crate::backend::select::Backend::HostProcess => {
            crate::process::ProcessProvider::new(root).map(Runtime::Process)
        }
        crate::backend::select::Backend::Namespaces => {
            crate::namespaces::NamespaceProvider::new(root).map(Runtime::Namespaces)
        }
    }
}

/// How the daemon of `backend` is launched: the same local options, and for
/// the namespace backend the image archive its root is unpacked from. Its
/// binds follow from the daemon's Store when it is launched. A process
/// daemon on Linux (the host environment's) runs on glibc as a namespaces
/// one does, and gets the same allocator limits, on its process alone.
#[cfg(target_os = "linux")]
fn launch_options(
    backend: crate::backend::select::Backend,
    identity: CommandIdentity,
    host: &Host,
    mount_home: Option<PathBuf>,
) -> Result<ProviderLaunchOptions, SdkRefusal> {
    Ok(match backend {
        crate::backend::select::Backend::HostProcess => ProviderLaunchOptions::Local {
            command_identity: identity,
            environment: vec![(
                "GLIBC_TUNABLES".to_owned(),
                crate::backend::namespaces::instance::spec::allocator_limits(),
            )],
            mount_home,
        },
        crate::backend::select::Backend::Namespaces => {
            let deploy = host
                .deploy()
                .ok_or_else(|| refused("InvalidInput", "missing `deploy`"))?;
            let (image, archive) = crate::backend::select::namespaces_image(deploy)?;
            ProviderLaunchOptions::Namespaces {
                command_identity: identity,
                // the daemon starts with `PATH` and its provider's kernel route only;
                // 2.0 passes it no platform setting (#533 step 17)
                environment: Vec::new(),
                image,
                archive,
                closed_ports: crate::lifecycle::network::closed_ports(),
                // a daemon start records none: `commands_environment` fills
                // it for the Sandbox's own start
                image_environment: Vec::new(),
            }
        }
    })
}

/// `options` of a Sandbox's start, with a namespaces one's image
/// environment, which its commands start from: read once, here, and kept
/// by the Sandbox (`select::image_environment`).
#[cfg(target_os = "linux")]
fn commands_environment(
    host: &Host,
    mut options: ProviderLaunchOptions,
) -> Result<ProviderLaunchOptions, SdkRefusal> {
    if let (
        ProviderLaunchOptions::Namespaces {
            image,
            archive,
            image_environment,
            ..
        },
        Some(deploy),
    ) = (&mut options, host.deploy())
    {
        *image_environment = crate::backend::select::image_environment(deploy, image, archive)?;
    }
    Ok(options)
}

/// A process Sandbox's start: its commands get no image environment.
#[cfg(not(target_os = "linux"))]
fn commands_environment(
    _: &Host,
    options: ProviderLaunchOptions,
) -> Result<ProviderLaunchOptions, SdkRefusal> {
    Ok(options)
}

#[cfg(not(target_os = "linux"))]
fn launch_options(
    _: crate::backend::select::Backend,
    identity: CommandIdentity,
    _: &Host,
    mount_home: Option<PathBuf>,
) -> Result<ProviderLaunchOptions, SdkRefusal> {
    Ok(ProviderLaunchOptions::Local {
        command_identity: identity,
        environment: Vec::new(),
        mount_home,
    })
}

/// Where this deployment puts Sandbox `id` under its runtime name `name`
/// (the one its start launched, or the one its record holds, which the
/// caller checked): `<deploy.localDir>/<name>`, computed from the
/// configuration, as a record's directory must be. With no deploy.localDir
/// configured, `recorded` (a record's own parent directory) stands in for
/// it: a call on a Sandbox follows its record (#529).
pub fn directory(
    deploy: Option<&Deploy>,
    id: &str,
    name: &str,
    recorded: Option<&Path>,
) -> Result<PathBuf, SdkRefusal> {
    let root = deploy
        .and_then(|deploy| deploy.local_dir.as_deref())
        .map(Path::new)
        .or(recorded)
        .ok_or_else(|| {
            refused(
                "InvalidInput",
                format!(
                    "Sandbox {id} is a local Sandbox; its record is used only with \
                     deploy.localDir configured"
                ),
            )
        })?;
    let plain = |path: &Path| {
        !path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    };
    let single = matches!(
        Path::new(name).components().collect::<Vec<_>>()[..],
        [Component::Normal(_)]
    );
    if !root.is_absolute() || !plain(root) || !single {
        return Err(refused(
            "InvalidInput",
            format!("local Sandbox directory {}/{name}", root.display()),
        ));
    }
    Ok(root.join(name))
}

/// The marker in a local Sandbox's directory naming, after realpath, the
/// directory of the record that owns it (#529).
const OWNER: &str = "owner";

/// Writes the Sandbox directory's `owner` marker once, mode 0600: the real
/// path of its record's directory `record`. A marker already there, or a
/// symlink in its place, refuses the start.
fn mark_owner(own: &Path, record: &Path) -> Result<(), SdkRefusal> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let real = std::fs::canonicalize(record).map_err(failed)?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(own.join(OWNER))
        .map_err(failed)?;
    file.write_all(real.as_os_str().as_encoded_bytes())
        .map_err(failed)
}

/// With no deploy.localDir, a record's `directory` is used only when it
/// is its own real path and its `owner` marker (not followed if a symlink)
/// names the real path of this record's folder `<root>/sandbox/<name>`.
/// Anything else, including a record made before the marker, is refused
/// before any effect.
pub fn owned(host: &Host, id: &str, own: &Path) -> Result<(), SdkRefusal> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let refuse = |why: String| {
        refused(
            "InvalidInput",
            format!(
                "Sandbox {id}'s local record names {}, {why}, so with no deploy.localDir it is \
                 neither used nor deleted; set deploy.localDir to the \
                 directory it was made under",
                own.display()
            ),
        )
    };
    match std::fs::canonicalize(own) {
        Ok(real) if real == own => {}
        Ok(real) => return Err(refuse(format!("which resolves to {}", real.display()))),
        Err(error) => return Err(refuse(format!("which cannot be resolved ({error})"))),
    }
    let mut marker = Vec::new();
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(own.join(OWNER))
        .and_then(|file| file.take(4096).read_to_end(&mut marker))
        .map_err(|error| refuse(format!("whose owner marker cannot be read ({error})")))?;
    let record =
        std::fs::canonicalize(crate::record::discovery::sandbox_dir(host)?).map_err(failed)?;
    if marker != record.as_os_str().as_encoded_bytes() {
        let named = String::from_utf8_lossy(&marker);
        return Err(refuse(format!(
            "whose owner marker names {named}, not {}",
            record.display()
        )));
    }
    Ok(())
}

/// The refusal for a failed start. Everything a local start makes is its
/// own (a directory and a child process), so each effect is known: the
/// daemon's last log lines are read once (the message quotes the last one,
/// the detail's `log` keeps them all), then it is stopped and its
/// directory deleted, each once (`Failed`). If that cleanup fails, the
/// outcome is `Unknown`, saying what is left. A daemon that made no
/// connection to its PostgreSQL Store's server (`pg`: the hosts it dials,
/// the Store and the caller's loopback hint) is `Unavailable`, naming them
/// and adding the hint when there is one. The detail's `daemon` is the
/// program that was started, which the call layer compares with this
/// build's.
fn abandon(
    id: &str,
    mut cause: String,
    sandbox: Option<Box<Daemon>>,
    daemon: &Path,
    pg: Option<(&str, &str, Option<&str>)>,
) -> SdkRefusal {
    let container = sandbox.as_ref().map(|s| s.identity().to_string());
    let mut log = None;
    let mut last_line = None;
    let mut left = None;
    if let Some(mut sandbox) = sandbox {
        match sandbox.log_tail(
            crate::lifecycle::serve::LOG_LINES,
            crate::lifecycle::serve::LOG_BYTES,
        ) {
            Ok(bytes) => {
                let text = String::from_utf8_lossy(&bytes).trim_end().to_owned();
                if let Some(last) = text.lines().rev().map(str::trim).find(|l| !l.is_empty()) {
                    last_line = Some(last.to_owned());
                    cause = format!("{cause}. Its daemon's last error: {last}");
                }
                log = Some(text);
            }
            Err(error) => cause = format!("{cause}; its daemon's log could not be read: {error}"),
        }
        let removed = sandbox.stop(1).and_then(|()| sandbox.delete());
        left = removed.err().map(|error| {
            format!(
                "its daemon {} could not be stopped and removed: {error}",
                sandbox.identity()
            )
        });
    }
    let pg_unreachable = left.is_none()
        && pg.is_some()
        && last_line.as_deref().is_some_and(|line| {
            line.contains("cannot reach PostgreSQL Store")
                || line.contains("Store open: physical Store I/O: pack persistence: Refused { status: \"Closed\" }")
        });
    let (code, message, removed) = match (left, pg_unreachable, pg) {
        (None, true, Some(pg)) => ("Unavailable", unreached(id, pg), container.is_some()),
        (None, _, _) => ("Failed", cause, container.is_some()),
        (Some(left), _, _) => (
            "Unknown",
            format!("creation of Sandbox {id} failed ({cause}); {left}"),
            false,
        ),
    };
    SdkRefusal {
        code: code.to_owned(),
        message,
        detail: SdkValue::map([
            ("container", SdkValue::opt_text(container)),
            ("removed", SdkValue::Bool(removed)),
            ("log", SdkValue::opt_text(log)),
            ("daemon", SdkValue::text(daemon.display().to_string())),
        ]),
    }
}

/// The refusal for a failed environment start: what it made (`sandbox`,
/// its directory and, for namespaces, its init stages) is stopped and
/// deleted, each once (`Failed`); if that fails the outcome is `Unknown`,
/// saying what is left.
fn abandon_environment(id: &str, cause: String, sandbox: Option<Box<Sandbox>>) -> SdkRefusal {
    let container = sandbox.as_ref().map(|s| s.identity().to_string());
    let left = sandbox.and_then(|mut sandbox| {
        let removed = sandbox.stop(1).and_then(|()| sandbox.delete());
        removed.err().map(|error| {
            format!(
                "its runtime {} could not be stopped and removed: {error}",
                sandbox.identity()
            )
        })
    });
    let (code, message, removed) = match left {
        None => ("Failed", cause, container.is_some()),
        Some(left) => (
            "Unknown",
            format!("creation of Sandbox {id} failed ({cause}); {left}"),
            false,
        ),
    };
    SdkRefusal {
        code: code.to_owned(),
        message,
        detail: SdkValue::map([
            ("container", SdkValue::opt_text(container)),
            ("removed", SdkValue::Bool(removed)),
        ]),
    }
}

/// Why Sandbox `id` did not start when its daemon made no connection to
/// its PostgreSQL Store's server (the daemon's own words, from a dial no
/// server answered): the hosts it dials and the Store, with the caller's
/// loopback hint when it has one (a name there may be a loopback address
/// the machine does not share).
fn unreached(id: &str, (pg_host, store, hint): (&str, &str, Option<&str>)) -> String {
    let at = match pg_host {
        "" => String::new(),
        host => format!(" at {host}"),
    };
    let message = format!(
        "Sandbox {id} did not start: its daemon cannot reach PostgreSQL Store {store}'s server{at}"
    );
    match hint {
        Some(hint) => format!("{message}; {hint}"),
        None => message,
    }
}
