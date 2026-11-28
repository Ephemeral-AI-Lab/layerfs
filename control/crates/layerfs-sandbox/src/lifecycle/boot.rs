//! Native and namespaces Sandboxes (`deploy.sandbox` `native` on macOS or
//! `namespaces` on Linux, LAYERFS_SANDBOX): the project's daemon runs as a
//! process on this kernel. Native isolates nothing
//! beyond the caller's own sandbox; namespaces adds Linux namespaces and a
//! cgroup. Linux starts no native Sandbox (#533 O27): `native` there is
//! refused before any effect.
//!
//! Each Sandbox gets a directory `<deploy.localDir>/<prefix><name>` (the
//! side's run root, `paths::run_root`, beside the image cache the
//! namespaces backend keeps there) holding its setup, overlay template and Workspace
//! mounts. A process daemon opens the installed Store where this process
//! opens it (`storePath`), so the daemon setup and the Store's locator name
//! that path; a namespaces daemon names its directory and the Store as its
//! own root shows them (`SANDBOX_DAEMON`, `SANDBOX_STORE`). The daemon
//! listens on 127.0.0.1 only. macOS serves loopback NFS as this user; Linux
//! namespaces keep the root FUSE daemon and nonroot commands (501:20) from
//! #402. Start, failure and reclaim: one attempt,
//! `Unknown` while the outcome is open, and a failed start's daemon stopped
//! and its directory deleted, each once.
use crate::lifecycle::registry::{SandboxState, SANDBOXES};
use crate::lifecycle::serve::OpenedStore;
use crate::route::machine::{Deploy, Host};
use crate::{CommandIdentity, Runtime, Sandbox};
use crate::{LaunchRequest, ProviderLaunchOptions};
use crate::{ProviderCreate, SandboxApi};
use layerfs_home::lock::mutex::lock;
use layerfs_home::reply::outcome::{failed, refused};
use layerfs_home::reply::values::required;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_protocol::{DaemonStore, KernelRoute};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

/// Starts the Sandbox the call names as a native (macOS) or namespaces
/// (Linux) daemon. Linux refuses `native` and requires root before any
/// effect. Called by
/// [`crate::lifecycle::serve::start`] under its folder's guard, with the
/// project's installed Store file or its PostgreSQL Store already read. A
/// namespaces root binds a sqlite Store's file and nothing for a PostgreSQL
/// Store, whose daemon dials the server (#535 §7.4). `platform` is the
/// one `create` checked, recorded with it.
pub fn start(
    (host, platform, place): (&Host, &str, Option<&(String, String)>),
    directory: &Path,
    project: OpenedStore,
    backend: crate::backend::select::Backend,
) -> Result<Arc<SandboxState>, SdkRefusal> {
    let deploy = host
        .deploy()
        .ok_or_else(|| refused("InvalidInput", "missing `deploy`"))?;
    // Inputs are read first, so a refused request leaves no creation intent.
    #[cfg(target_os = "linux")]
    if backend == crate::backend::select::Backend::HostProcess {
        return Err(refused(
            "Unsupported",
            crate::backend::select::NATIVE_ON_LINUX,
        ));
    }
    if cfg!(target_os = "linux") && crate::record::discovery::user().0 != 0 {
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
    let store = match host.store_path.as_deref() {
        Some(path) if Path::new(path).is_absolute() => path.to_owned(),
        _ => {
            return Err(refused(
                "InvalidInput",
                "a local Sandbox's daemon opens the client's storePath (LAYERFS_STORE_PATH), an absolute path",
            ))
        }
    };
    let id = host.sandbox()?;
    start_named(
        (host, platform, place),
        directory,
        id,
        project,
        (runtime, backend, executable, store),
    )
}

/// Starts Sandbox `id`: directory and daemon on the installed Store, its
/// first control connection, then its records in its folder `directory`.
fn start_named(
    (host, platform, place): (&Host, &str, Option<&(String, String)>),
    directory: &Path,
    id: &str,
    project: OpenedStore,
    (runtime, backend, executable, store): (
        Runtime,
        crate::backend::select::Backend,
        PathBuf,
        String,
    ),
) -> Result<Arc<SandboxState>, SdkRefusal> {
    let name = host.project.as_str();
    let sandbox_name = crate::lifecycle::serve::sandbox_name(host.deploy(), id)?;
    let paths = runtime.native_paths(&sandbox_name).map_err(failed)?;
    let path_text = |path: &Path| {
        path.to_str()
            .map(str::to_owned)
            .ok_or_else(|| refused("InvalidInput", "deploy.localDir must be UTF-8"))
    };
    let controller = layerfs_protocol::duplex::generate_keypair().map_err(failed)?;
    let daemon = layerfs_protocol::duplex::generate_keypair().map_err(failed)?;
    let route = match backend {
        crate::backend::select::Backend::HostProcess => KernelRoute::Nfs,
        _ => KernelRoute::Fuse,
    };
    // the Store's path in the daemon's filesystem: this one for a process; a
    // namespaces root binds the Store's directory at `SANDBOX_STORE`
    let namespaces = backend == crate::backend::select::Backend::Namespaces;
    let (machine_store, mut store_file) = (PathBuf::from(&store), None);
    let store = match machine_store.file_name() {
        Some(name) if namespaces => path_text(&Path::new(crate::SANDBOX_STORE).join(name))?,
        _ => store,
    };
    let (file, daemon_store) = match project {
        OpenedStore::File(file) => {
            let (project, installed) = *file;
            let mut existing = project.manifest.clone();
            existing.daemon_sqlite = installed.daemon_sqlite.clone();
            existing.locator = store.clone();
            store_file = namespaces.then(|| machine_store.clone());
            (
                Some((project, installed)),
                DaemonStore::Sqlite {
                    locator: store.clone(),
                    install: Some(existing),
                },
            )
        }
        OpenedStore::Postgres(selected) => (None, *selected),
    };
    let mut setup =
        crate::lifecycle::serve::setup(daemon.private, controller.public, daemon_store, route);
    // macOS uses the caller; Linux keeps #402's separate nonroot identity.
    #[cfg(target_os = "macos")]
    {
        (setup.command_uid, setup.command_gid) = crate::record::discovery::user();
    }
    // a namespaces daemon names its directory as its own root shows it
    setup.overlay = match paths.overlay.strip_prefix(&paths.directory) {
        Ok(overlay) if namespaces => path_text(&Path::new(crate::SANDBOX_DAEMON).join(overlay))?,
        _ => path_text(&paths.overlay)?,
    };
    // #846: a process daemon mounts in the home's `sandbox/<name>/workspaces`,
    // beside the Sandbox's records; a namespaces one at `/layerfs/workspaces`
    // in the Sandbox's own root
    let mount_home = match backend {
        crate::backend::select::Backend::HostProcess => Some(directory.join("workspaces")),
        crate::backend::select::Backend::Namespaces => None,
    };
    setup.mounts = match (backend, &mount_home) {
        (_, Some(home)) => path_text(home)?,
        (crate::backend::select::Backend::Namespaces, None) => crate::SANDBOX_MOUNTS.to_owned(),
        _ => path_text(&paths.mounts)?,
    };
    let identity = CommandIdentity {
        uid: setup.command_uid,
        gid: setup.command_gid,
    };
    setup.encode().map_err(failed)?;
    let daemon_locator = match &setup.store {
        DaemonStore::Sqlite { locator, .. } => locator.clone(),
        _ => String::new(),
    };
    let store = host.open_args().store;
    let labels = crate::lifecycle::serve::labels(name, store.as_deref(), id);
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
            name: sandbox_name.clone(),
            daemon_executable: executable.clone(),
            daemon_config: Vec::new(),
            labels,
            startup_timeout: crate::lifecycle::serve::STARTUP,
            options,
        },
        setup,
        store_file,
        controller_private: controller.private,
        daemon_peer: daemon.public,
    };
    let created = match &file {
        Some((project, _)) => {
            let mut manifest = project.manifest.clone();
            manifest.locator = daemon_locator.clone();
            api.create_provider_file(request, &project.store, &manifest)
        }
        None => api.create_provider_postgres(request),
    };
    let created = created.map_err(|mut failure| {
        drop(failure.control.take());
        // the machine cannot give the Sandbox its network: `Unavailable`,
        // naming the fix, once whatever the start made is removed
        let unavailable = matches!(
            &failure.cause,
            crate::SandboxCause::Provider(provider)
                if matches!(provider.cause, crate::RuntimeError::Unavailable(_))
        );
        let pg = pg_host
            .as_deref()
            .filter(|_| failure.phase == crate::SandboxPhase::Listener)
            .map(|pg_host| (pg_host, host.store.as_str(), host.reach_hint.as_deref()));
        let mut refusal = abandon(
            id,
            format!(
                "Sandbox {id} did not start: it stopped {}: {}",
                failure.phase.words(),
                failure.cause
            ),
            failure.runtime.take(),
            &executable,
            pg,
        );
        if unavailable && refusal.code == "Failed" {
            refusal.code = "Unavailable".to_owned();
        }
        refusal
    })?;
    let instance = created.startup.instance;
    let (sandbox, control, identity) = crate::internal::split_provider(created);
    let endpoint = match sandbox.endpoint() {
        Ok(endpoint) => endpoint,
        Err(error) => {
            drop(control);
            return Err(abandon(
                id,
                format!(
                    "Sandbox {id} did not start: its daemon's address could not be read: {error}"
                ),
                Some(sandbox),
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
        project: name.to_owned(),
        name: sandbox_name,
        directory: directory.to_owned(),
        runtime: Some(sandbox),
        identity,
        controls: crate::route::daemon::channel::pool::Controls::new(control, dial),
        mounts: Default::default(),
    };
    let recorded = (|| {
        let own = self::directory(host.deploy(), id, &state.name, None)?;
        mark_owner(&own, directory)?;
        crate::record::discovery::save_sandbox(
            &state.directory,
            &state,
            (host, platform, place),
            controller.private,
            daemon.public,
            instance,
        )
    })();
    if let Err(refusal) = recorded {
        // The daemon runs and is this start's own: it is stopped and its
        // directory deleted like any failed start's, and the keys written
        // so far are removed, so the name is free again.
        let SandboxState { runtime, .. } = state;
        let _ = std::fs::remove_file(directory.join("control.json"));
        return Err(abandon(
            id,
            format!(
                "Sandbox {id} did not start: its records could not be written: {}",
                refusal.message
            ),
            runtime,
            &executable,
            None,
        ));
    }
    let state = Arc::new(state);
    lock(&SANDBOXES)?.insert(state.directory.clone(), state.clone());
    Ok(state)
}

/// The local runtime this host offers, over `root`: macOS loopback NFS as
/// this user, or Linux namespaces with a root FUSE daemon (this module is
/// built on those two only). Linux has no native runtime (#533 O27).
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
        crate::backend::select::Backend::HostProcess => Err(crate::RuntimeError::Unsupported(
            crate::backend::select::NATIVE_ON_LINUX,
        )),
        crate::backend::select::Backend::Namespaces => {
            crate::namespaces::NamespaceProvider::new(root).map(Runtime::Namespaces)
        }
    }
}

/// How the daemon of `backend` is launched: the same local options, and for
/// the namespace backend the image archive its root is unpacked from. Its
/// binds follow from the daemon's Store when it is launched.
#[cfg(target_os = "linux")]
fn launch_options(
    backend: crate::backend::select::Backend,
    identity: CommandIdentity,
    host: &Host,
    _: Option<PathBuf>,
) -> Result<ProviderLaunchOptions, SdkRefusal> {
    Ok(match backend {
        crate::backend::select::Backend::HostProcess => {
            return Err(refused(
                "Unsupported",
                crate::backend::select::NATIVE_ON_LINUX,
            ))
        }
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
            }
        }
    })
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
    sandbox: Option<Box<Sandbox>>,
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

#[cfg(test)]
mod tests {
    /// A daemon that made no connection says so, naming the hosts it dials,
    /// and adds the caller's loopback hint only when the caller gave one.
    #[test]
    fn a_daemon_that_made_no_connection_carries_the_caller_s_hint() {
        let hint = "if its host is a loopback address on the lima machine dev (a hosts entry can make a name one), the machine does not share this host's loopback; give the Store a host the machine reaches (host.lima.internal), or give the machine its own URL with `layerfs store connect pg <url> --machine dev`";
        let with = super::unreached("s1", ("db.example", "pg", Some(hint)));
        assert_eq!(
            with,
            format!("Sandbox s1 did not start: its daemon cannot reach PostgreSQL Store pg's server at db.example; {hint}")
        );
        let without = super::unreached("s1", ("10.0.0.5", "pg", None));
        assert_eq!(
            without,
            "Sandbox s1 did not start: its daemon cannot reach PostgreSQL Store pg's server at 10.0.0.5"
        );
        let socket = super::unreached("s1", ("", "pg", None));
        assert!(socket.ends_with("Store pg's server"), "{socket}");
    }
}
