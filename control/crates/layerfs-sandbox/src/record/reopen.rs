//! What a Sandbox's record says runs it (#536 §9.2): a local daemon process
//! (native, macOS) or a namespaces Sandbox (Linux), read from the record
//! alone and reopened or deleted through its backend. A record of the
//! retired docker backend (D-8, layerfs-project#111) is refused: nothing it
//! names is reopened or deleted here. A local record this build does not
//! read ([`unread`]: a field missing or of another shape, or a native
//! record on Linux) is refused with the records-only `sandbox remove` as
//! its fix, and that remove takes it without a signal (RV3 FAIL 2, 3).
#[cfg(target_os = "linux")]
use crate::backend::select::NAMESPACES;
use crate::backend::select::NATIVE;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::process;
use crate::record::DaemonRecord;
use crate::route::machine::Host;
use crate::LocalRecord;
#[cfg(target_os = "linux")]
use crate::SandboxRecord;
use crate::{ContainerId, Sandbox, WireFailure};
use layerfs_home::reply::outcome::shell_word;
use layerfs_home::reply::outcome::{failed, refused, with_fix};
use layerfs_os::process::LocalProcess;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::PathBuf;

/// A daemon record's runtime id, required.
fn container(value: &DaemonRecord) -> Result<&str> {
    layerfs_home::reply::values::required(value.container(), "container")
}

type Result<T> = std::result::Result<T, SdkRefusal>;

/// A Sandbox whose daemon no longer runs: its process is gone, or stopped
/// (it closed when idle), which lost every mount in it. Only its records
/// hold its name; the next mount reclaims them.
/// Its daemon is a process on either backend (native or namespaces), so
/// the message names the daemon, not a container.
pub fn gone(id: &str, container: &str, stopped: bool) -> SdkRefusal {
    let state = if stopped { "has stopped" } else { "is gone" };
    SdkRefusal {
        code: "NoSuchSandbox".to_owned(),
        message: format!(
            "the daemon of Sandbox {id} {state}, and every Workspace that was in it with it"
        ),
        detail: SdkValue::map([
            ("sandbox", SdkValue::text(id)),
            ("container", SdkValue::text(container)),
            ("containerGone", SdkValue::Bool(true)),
            ("containerStopped", SdkValue::Bool(stopped)),
        ]),
    }
}
/// The refusal of every call but `sandbox.remove` on Sandbox `id`, recorded
/// under the retired docker backend (D-8, layerfs-project#111): its
/// container (`container`, when its record names it) is never reopened,
/// stopped or deleted here.
pub fn retired(id: &str, container: Option<&str>) -> SdkRefusal {
    refused(
        "Unsupported",
        format!(
            "Sandbox {id} was created on the docker Sandbox backend, which this build no longer \
             runs (a docker machine's Sandboxes now run in namespaces in its worker): \
             `layerfs sandbox remove {id}` removes its records, {}, and `layerfs sandbox create` \
             makes it again",
            container_fix(container)
        ),
    )
}

/// The refusal of every call but `sandbox.remove` on Sandbox `id`, whose
/// record an earlier build wrote (layout 3 or 4): it is never migrated or
/// reopened. `sandbox remove` forgets its
/// records (its daemon, if it still runs, is not signalled) and `sandbox
/// create` makes it again.
pub fn layout_3(id: &str) -> SdkRefusal {
    if super::built_ins::is_host(id) {
        return with_fix(
            refused(
                "Unsupported",
                "The host environment belongs to an earlier build. After its Workspaces are \
                 unmounted, `layerfs sandbox remove host` forgets its records without stopping \
                 its processes. The next `layerfs workspace mount --host` recreates it.",
            ),
            crate::status::state::remove_fix(id),
        );
    }
    let refusal = refused(
        "Unsupported",
        format!(
            "Sandbox {id} was created by an earlier build whose records layout this build does \
             not run: `layerfs sandbox remove {id}` removes its records, then \
             `layerfs sandbox create {id}` makes it again as an environment its mounts start \
             daemons in"
        ),
    );
    with_fix(refusal, crate::status::state::remove_fix(id))
}

/// How the container of a Sandbox of the retired docker backend goes:
/// `docker rm -f` with the name its record keeps; a record that keeps none
/// says so, since this build does not compute an older name.
pub fn container_fix(container: Option<&str>) -> String {
    match container {
        Some(container) => format!("`docker rm -f {container}` removes its container"),
        None => "its record does not name its container (`docker ps -a` lists them)".to_owned(),
    }
}

/// What a Sandbox record names: a local daemon process (`runtime`
/// `native`) with its directory and port, or a namespace Sandbox (`runtime`
/// `namespaces`) with its own runtime, record and directory.
pub enum Recorded {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Local {
        directory: PathBuf,
        id: ContainerId,
        labels: Vec<(String, String)>,
    },
    #[cfg(target_os = "linux")]
    Namespaces(crate::Runtime, ContainerId, Box<SandboxRecord>),
}
/// Reads Sandbox `id`'s record's runtime.
/// The record alone decides (#529): a caller's deployment backend is not
/// consulted, so every call on a Sandbox reopens it by its own runtime.
pub fn recorded(host: &Host, id: &str, value: &DaemonRecord) -> Result<Recorded> {
    if let Some(why) = unread(value) {
        let refusal = refused(
            "InvalidInput",
            format!(
                "Sandbox {id}'s record is not one this build reads ({why}), so it is neither \
                 reopened nor signalled: `layerfs sandbox remove {id}` removes its records alone"
            ),
        );
        return Err(with_fix(refusal, crate::status::state::remove_fix(id)));
    }
    #[cfg(target_os = "linux")]
    if value.runtime() == Some(NAMESPACES) {
        return namespaces_record(host, id, value);
    }
    // a process environment: every macOS one, and the host environment
    // on Linux
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if value.runtime() == Some(NATIVE) {
        return local_record(host, id, value);
    }
    match value.runtime() {
        None | Some("docker") => Err(retired(id, value.name())),
        // the former `local` runtime (an earlier, unmerged build), or one
        // this host does not run: nothing it names is used or deleted
        Some(other) => Err(refused(
            "InvalidInput",
            format!(
                "Sandbox {id} is a {other} Sandbox, which this host never reopens, so the record \
                 is neither used nor deleted. Remove what it left by hand, then delete \
                 the folder {}",
                crate::record::discovery::sandbox_dir(host)?.display()
            ),
        )),
    }
}
/// Why a local Sandbox record (`runtime` `native` or `namespaces`) is not
/// one this build reads, or `None` when it is, or is not local. A local
/// record is unread when it is a native
/// record on a build that runs no process Sandbox (only macOS and Linux,
/// for the host environment, run one), or a field a
/// 2.0 record always has that is missing or of another shape (`directory`,
/// `name`, `container`, `pid`, `boot`, `start`, `port`, `labels`; a
/// namespaces record's `image`). Its identity cannot be checked, so
/// nothing is signalled through it.
pub fn unread(value: &DaemonRecord) -> Option<String> {
    let runtime = value.runtime()?;
    if runtime == NATIVE && !cfg!(any(target_os = "linux", target_os = "macos")) {
        return Some("a native Sandbox, which this build runs on macOS and Linux only".to_owned());
    }
    if runtime != NATIVE && runtime != crate::backend::select::NAMESPACES {
        return None;
    }
    let checked = || -> Result<()> {
        layerfs_home::reply::values::required(value.directory(), "directory")?;
        layerfs_home::reply::values::required(value.name(), "name")?;
        ContainerId::parse(container(value)?).map_err(failed)?;
        // a daemon's record names its process and port; a namespaces
        // environment's its init stage; a native environment neither, and
        // one that names a process names all of it
        let named = value.store().is_some() || value.pid().is_some();
        if named || runtime == crate::backend::select::NAMESPACES {
            recorded_process(value)?;
        }
        if value.store().is_some() {
            let port = value
                .port()
                .ok_or_else(|| refused("InvalidInput", "local Sandbox record port"))?;
            u16::try_from(port).map_err(failed)?;
        }
        value.labels()?;
        if runtime == crate::backend::select::NAMESPACES {
            let image = layerfs_home::reply::values::required(value.image(), "image")?;
            crate::Image::parse(image).map_err(failed)?;
        }
        Ok(())
    };
    checked().err().map(|refusal| refusal.message)
}
/// Whether `name`, a record's own run-folder name, is one this home gives
/// Sandbox `id`: `given` ([`crate::lifecycle::serve::sandbox_name`]), or
/// the name a build before layerfs-project#752 (c2) gave it, with the home
/// id's first 8 hex digits ([`layerfs_home::names::legacy_prefix`]), so a
/// home made then still reopens its Sandboxes and their daemons (#980).
/// Nothing is stripped from `name`.
fn ours(host: &Host, id: &str, name: &str, given: &str) -> bool {
    name == given
        || layerfs_home::disk::opened(&host.home).is_ok_and(|file| {
            name == format!("{}{}", layerfs_home::names::legacy_prefix(&file.id), id)
        })
}
/// The run-folder name of Sandbox `id`'s running environment, as its
/// record `environment` carries it when [`ours`]: the folder a daemon
/// started there makes its `daemon/<store>` in, and the name that daemon's
/// record keeps, so a home made before layerfs-project#752 (c2) starts new
/// daemons in its 8-hex folder (#980). Any other name: the one this home
/// gives ([`crate::lifecycle::serve::sandbox_name`]).
pub fn environment_name(host: &Host, id: &str, environment: &DaemonRecord) -> Result<String> {
    let given = crate::lifecycle::serve::sandbox_name(host.deploy(), id)?;
    Ok(match environment.name() {
        Some(name) if ours(host, id, name, &given) => name.to_owned(),
        _ => given,
    })
}
/// A local record is used only where this deployment puts that Sandbox:
/// its own `name` must be exactly the one this deployment gives Sandbox `id`
/// (`<prefix><id>`, [`crate::lifecycle::serve::sandbox_name`]) and its
/// directory exactly `<LAYERFS_LOCAL_DIR>/<that name>`, so a damaged,
/// edited or stale record (another
/// LAYERFS_LOCAL_DIR or prefix) never points a delete elsewhere.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn local_record(host: &Host, id: &str, value: &DaemonRecord) -> Result<Recorded> {
    let (directory, record) = local_record_of(host, id, value)?;
    local(directory, record, value)
}
/// The local environment in `directory` that `record` names.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn local(directory: PathBuf, record: LocalRecord, value: &DaemonRecord) -> Result<Recorded> {
    Ok(Recorded::Local {
        directory,
        id: ContainerId::parse(container(value)?).map_err(failed)?,
        labels: record.labels,
    })
}
/// A record's directory and physical facts, checked against where this
/// deployment puts that Sandbox: under its LAYERFS_LOCAL_DIR when it sets
/// one, else (#529: the record decides, so a caller of another backend has
/// none) beside the record's own directory, which must still carry a
/// name this deployment gives Sandbox `id`
/// ([`crate::lifecycle::serve::sandbox_name`]) and be owned by this record
/// ([`crate::lifecycle::boot::owned`]).
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn local_record_of(host: &Host, id: &str, value: &DaemonRecord) -> Result<(PathBuf, LocalRecord)> {
    let directory = PathBuf::from(layerfs_home::reply::values::required(
        value.directory(),
        "directory",
    )?);
    // the Sandbox's own name, exactly the one this deployment gives it:
    // nothing is stripped from it
    let name = layerfs_home::reply::values::required(value.name(), "name")?;
    let given = crate::lifecycle::serve::sandbox_name(host.deploy(), id)?;
    let named = ours(host, id, name, &given);
    let expected = crate::lifecycle::boot::directory(host.deploy(), id, name, directory.parent())?;
    if !named || directory != expected {
        let refusal = refused(
            "InvalidInput",
            format!(
                "Sandbox {id}'s local record names {} (as {name}), but this deployment puts it at \
                 {}: the record is damaged or from another LAYERFS_LOCAL_DIR or prefix, so it is \
                 neither used nor deleted. Remove what it left by hand, then delete \
                 the folder {}",
                directory.display(),
                expected.display(),
                crate::record::discovery::sandbox_dir(host)?.display()
            ),
        );
        // a name this deployment does not give: `sandbox remove` removes
        // its records alone
        return Err(match named {
            false => layerfs_home::reply::outcome::with_fix(
                refusal,
                format!("layerfs sandbox remove {id}", id = shell_word(id)),
            ),
            true => refusal,
        });
    }
    if (host.deploy())
        .and_then(|deploy| deploy.local_dir.as_deref())
        .is_none()
    {
        crate::lifecycle::boot::owned(host, id, &directory)?;
    }
    local_parts(value)
}
/// A local record's directory and physical facts, unchecked: a native
/// environment has no process (its pid is 0) and no environment a port.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn local_parts(value: &DaemonRecord) -> Result<(PathBuf, LocalRecord)> {
    let directory = PathBuf::from(layerfs_home::reply::values::required(
        value.directory(),
        "directory",
    )?);
    let name = layerfs_home::reply::values::required(value.name(), "name")?;
    let process = match value.pid() {
        Some(_) => recorded_process(value)?,
        None => LocalProcess {
            pid: 0,
            start: 0,
            boot: None,
        },
    };
    let port = match value.port() {
        Some(port) => u16::try_from(port).map_err(failed)?,
        None => 0,
    };
    let record = LocalRecord {
        name: name.to_owned(),
        pid: process.pid,
        start_time: process.start,
        boot: process.boot,
        port,
        labels: value.labels()?,
    };
    Ok((directory, record))
}
/// The daemon (native) or init (namespaces) process a local record names:
/// its id, start time and boot.
pub fn recorded_process(value: &DaemonRecord) -> Result<LocalProcess> {
    let pid = value
        .pid()
        .ok_or_else(|| refused("InvalidInput", "local Sandbox record pid"))?;
    let boot = value
        .boot()
        .filter(|hex| hex.len() == 32)
        .and_then(|hex| u128::from_str_radix(hex, 16).ok())
        .ok_or_else(|| refused("InvalidInput", "local Sandbox record boot"))?;
    Ok(LocalProcess {
        pid: u32::try_from(pid).map_err(failed)?,
        start: layerfs_home::reply::values::required(value.start(), "start")?
            .parse::<u64>()
            .map_err(failed)?,
        boot: Some(boot),
    })
}
/// A namespaces record is used only where its directory checks put that
/// Sandbox ([`local_record_of`]), by any deployment (#529: the record
/// decides).
#[cfg(target_os = "linux")]
fn namespaces_record(host: &Host, id: &str, value: &DaemonRecord) -> Result<Recorded> {
    let (directory, local) = local_record_of(host, id, value)?;
    namespaces(id, directory, local, value)
}
/// The namespaces Sandbox in `directory` that `local` and its record name.
#[cfg(target_os = "linux")]
fn namespaces(
    id: &str,
    directory: PathBuf,
    local: LocalRecord,
    value: &DaemonRecord,
) -> Result<Recorded> {
    let image = layerfs_home::reply::values::required(value.image(), "image")?;
    let image = crate::Image::parse(image).map_err(|error| {
        refused(
            "InvalidInput",
            format!(
                "Sandbox {id} is a namespaces Sandbox whose record names no image digest \
                 ({error}); it cannot be given a root, so it is neither reopened nor deleted"
            ),
        )
    })?;
    let network = value.network().map(str::to_owned);
    let record = crate::NamespaceRecord {
        local,
        image,
        network,
        inner: value.inner(),
    };
    let root = (directory.parent())
        .ok_or_else(|| refused("InvalidInput", "namespaces Sandbox directory"))?;
    let provider = crate::namespaces::NamespaceProvider::new(root).map_err(|error| {
        refused(
            "Unsupported",
            format!(
                "namespaces Sandbox at {} cannot run on this host: {error}",
                directory.display()
            ),
        )
    })?;
    Ok(Recorded::Namespaces(
        crate::Runtime::Namespaces(provider),
        ContainerId::parse(container(value)?).map_err(failed)?,
        Box::new(SandboxRecord::Namespaces(record)),
    ))
}

impl Recorded {
    /// Stop an exact recorded runtime without endpoint admission or daemon RPC.
    pub fn stop_now(self) -> Result<()> {
        match self.for_stop()? {
            Some(mut owner) => owner.stop(0).map_err(crate::route::daemon::refusal::wire),
            None => Ok(()),
        }
    }
    /// The exact recorded runtime, reopened for a stop that has not started:
    /// nothing is signalled here, so a refusal leaves the runtime as it was.
    /// `None`: the runtime is already stopped.
    pub fn for_stop(self) -> Result<Option<Box<Sandbox>>> {
        Ok(Some(match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Local {
                directory,
                id,
                labels,
            } => match process::Sandbox::reopen_environment(directory, id, labels) {
                Ok(owner) => Box::new(Sandbox::Process(owner)),
                Err(error) if error.container_stopped() => return Ok(None),
                Err(error) => return Err(crate::route::daemon::refusal::wire(error)),
            },
            #[cfg(target_os = "linux")]
            Self::Namespaces(runtime, id, record) => match runtime.reopen(id, &record) {
                Ok(owner) => Box::new(owner),
                Err(error) if error.container_stopped() => return Ok(None),
                Err(error) => return Err(crate::route::daemon::refusal::wire(error)),
            },
        }))
    }
    /// The runtime, observed running once (it starts nothing).
    pub fn reopen(self) -> std::result::Result<Box<Sandbox>, Box<WireFailure>> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Local {
                directory,
                id,
                labels,
            } => process::Sandbox::reopen_environment(directory, id, labels)
                .map(|s| Box::new(Sandbox::Process(s))),
            #[cfg(target_os = "linux")]
            Self::Namespaces(runtime, id, record) => runtime.reopen(id, &record).map(Box::new),
        }
    }
    /// The runtime found stopped, for its one Delete: a process
    /// environment's folder while it is there (it has no process of its
    /// own, so its Delete needs no stop), `None` once it is gone.
    pub fn stopped(self) -> Option<Box<Sandbox>> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Local {
                directory,
                id,
                labels,
            } => process::Sandbox::reopen_environment(directory, id, labels)
                .ok()
                .map(|env| Box::new(Sandbox::Process(env))),
            #[cfg(target_os = "linux")]
            Self::Namespaces(runtime, id, record) => Some(Box::new(
                runtime
                    .reopen_stopped(id, &record)
                    .map_err(failed)
                    .expect("validated record"),
            )),
        }
    }
}

/// What a daemon's record (`daemon/<store>/record.json`) names: its
/// process in its folder `daemon/<store>` of its environment's directory.
pub struct RecordedDaemon {
    directory: PathBuf,
    id: ContainerId,
    record: LocalRecord,
    /// A process daemon (`runtime` `process`), not a namespaces one.
    process: bool,
}

/// Reads the record of a daemon of Sandbox `id`: used only when its folder
/// is `daemon/<store>` of the directory this deployment gives that
/// Sandbox (checked as an environment's is), and its record a local one
/// this build reads.
pub fn recorded_daemon(host: &Host, id: &str, value: &DaemonRecord) -> Result<RecordedDaemon> {
    if let Some(why) = unread(value) {
        let refusal = refused(
            "InvalidInput",
            format!(
                "a daemon record of Sandbox {id} is not one this build reads ({why}), so it is \
                 neither reopened nor signalled: `layerfs sandbox remove {id}` removes its records"
            ),
        );
        return Err(with_fix(refusal, crate::status::state::remove_fix(id)));
    }
    let store = layerfs_home::reply::values::required(value.store(), "store")?;
    let (directory, record) = local_parts(value)?;
    let name = layerfs_home::reply::values::required(value.name(), "name")?;
    let given = crate::lifecycle::serve::sandbox_name(host.deploy(), id)?;
    // the environment's folder is the recorded name's when that is one this
    // home gives (a home made before layerfs-project#752 c2 keeps its 8-hex
    // name, #980); any other name is checked against the given one
    let named = ours(host, id, name, &given);
    let folder = if named { name } else { given.as_str() };
    let environment = directory.parent().and_then(std::path::Path::parent);
    let expected = crate::lifecycle::boot::directory(host.deploy(), id, folder, None)
        .or_else(|_| {
            let recorded = environment.and_then(std::path::Path::parent);
            crate::lifecycle::boot::directory(host.deploy(), id, folder, recorded)
        })?
        .join("daemon")
        .join(store);
    if !named || directory != expected {
        return Err(refused(
            "InvalidInput",
            format!(
                "Sandbox {id}'s daemon record names {}, but this deployment puts that daemon at \
                 {}: the record is damaged or from another root, so it is neither used nor deleted",
                directory.display(),
                expected.display()
            ),
        ));
    }
    Ok(RecordedDaemon {
        directory,
        id: ContainerId::parse(container(value)?).map_err(failed)?,
        record,
        process: value.runtime() == Some(NATIVE),
    })
}

impl RecordedDaemon {
    /// The daemon, observed running once (it starts nothing).
    pub fn reopen(self) -> std::result::Result<crate::Daemon, Box<WireFailure>> {
        crate::Daemon::reopen(self.directory, self.id, &self.record, self.process)
    }
    /// The daemon found stopped: only its one Delete is admitted.
    pub fn stopped(self) -> crate::Daemon {
        crate::Daemon::stopped(self.directory, self.id, &self.record, self.process)
    }
    /// The daemon reopened for a stop that has not started: nothing is
    /// signalled here, and a recorded pid that now names another process
    /// is refused. `None` when it is already gone.
    pub fn for_stop(self) -> Result<Option<crate::Daemon>> {
        let (directory, id, record) = (self.directory.clone(), self.id, self.record.clone());
        match crate::Daemon::reopen_for_stop(directory, id, &record, self.process) {
            Ok(daemon) => Ok(Some(daemon)),
            Err(error) if error.container_stopped() => Ok(None),
            Err(error) => Err(crate::route::daemon::refusal::wire(error)),
        }
    }
    /// [`Self::for_stop`] for the close of a daemon found gone, busy or of
    /// another build (`lifecycle::serve::reclaim_daemon`, review F2). Its
    /// recorded process is looked at first: proven gone (its boot ended, no
    /// process has its id, or the pid now names another process or an
    /// ended one) is `None`, and nothing is signalled; that exact process
    /// running is reopened for its stop. `Err` when it is neither: its
    /// process could not be read (a permission refusal, a boot id that
    /// cannot be read, a record with no boot), or the reopen refused, so it
    /// may still run and nothing may be deleted under it.
    pub fn for_close(self) -> Result<Option<crate::Daemon>> {
        let process = LocalProcess {
            pid: self.record.pid,
            start: self.record.start_time,
            boot: self.record.boot,
        };
        if process.boot.is_some() && process.gone() {
            return Ok(None);
        }
        if process.boot.is_none() || !process.alive() {
            return Err(refused(
                "Unavailable",
                "its recorded process could not be read: it is neither running nor proven gone",
            ));
        }
        let (directory, id, record) = (self.directory.clone(), self.id, self.record.clone());
        match crate::Daemon::reopen_for_stop(directory, id, &record, self.process) {
            Ok(daemon) => Ok(Some(daemon)),
            Err(error) if error.container_stopped() || error.identity_changed() => Ok(None),
            Err(error) => Err(crate::route::daemon::refusal::wire(error)),
        }
    }
}
