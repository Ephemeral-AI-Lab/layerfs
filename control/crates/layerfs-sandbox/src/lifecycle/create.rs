//! `sandbox.create`: an incomplete prior claim is destroyed under the folder
//! guard, the name is claimed under the home lock, and the Sandbox's
//! environment starts on its machine (records layout 5: bound to no project,
//! no daemon yet). Its result is recorded in one write. Its progress is
//! the image copy's phases when it names an image, then `start`.
use super::super::record::{self, SandboxRecord};
use crate::route::machine::send::Asked;
use crate::route::machine::{Call, Message, Started};
use layerfs_home::disk;
use layerfs_home::disk::paths;
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::shell_word;
use layerfs_home::reply::outcome::{public_code, refused, with_fix, FIX};
use layerfs_protocol::sdk::SdkRefusal;
use std::path::Path;

/// `sandbox.create(name, { machine, image, workspaces })`.
#[derive(Clone, Debug, Default)]
pub struct CreateRequest {
    /// The Sandbox's name.
    pub name: String,
    /// The machine it names; none (or empty) is this host's machine.
    pub machine: Option<String>,
    /// The image a namespaces Sandbox runs: a digest, Docker image Id or
    /// Docker reference, copied to the machine when it does not hold it.
    pub image: Option<String>,
    /// The Workspaces each of its daemons holds at most (K); none takes
    /// its machine's, else [`crate::lifecycle::serve::WORKSPACES`].
    pub workspaces: Option<u32>,
}

/// A Sandbox just started, as recorded.
pub struct Created {
    /// Its record.
    pub record: SandboxRecord,
}

/// `--workspaces K`, checked before any effect: 1 to
/// [`crate::lifecycle::serve::MAX_WORKSPACES`].
pub fn workspaces_bound(k: i64) -> Result<u32, SdkRefusal> {
    match u32::try_from(k) {
        Ok(k) if (1..=crate::lifecycle::serve::MAX_WORKSPACES).contains(&k) => Ok(k),
        _ => Err(refused(
            "InvalidInput",
            format!(
                "--workspaces is the Workspaces each daemon of a Sandbox holds at most: 1 to {}, not {k}",
                crate::lifecycle::serve::MAX_WORKSPACES
            ),
        )),
    }
}

/// The Workspaces a daemon of Sandbox `record` holds at most (K, D9): its
/// create's `--workspaces`, else its machine's, else
/// [`crate::lifecycle::serve::WORKSPACES`]. What a mount starts its daemon
/// with, and what `sandbox.get` answers as `workspace_capacity`.
pub fn workspaces_k(home: &Path, record: &SandboxRecord) -> Result<u32, SdkRefusal> {
    if let Some(k) = record.workspaces() {
        return Ok(k);
    }
    let machine = layerfs_machine::record::machine::MachineRecord::read(home, record.machine())?;
    Ok((machine.and_then(|machine| machine.int("workspaces")))
        .and_then(|k| u32::try_from(k).ok())
        .unwrap_or(crate::lifecycle::serve::WORKSPACES))
}

/// Starts the Sandbox's environment on the machine the call names, or with
/// none on this host's machine. Which Stores' daemons may run there is
/// checked by each mount (`workspace mount`), not here: a Sandbox is bound
/// to no project.
pub fn create(
    home: &Path,
    events: &mut Events<'_>,
    request: &CreateRequest,
) -> Result<Created, SdkRefusal> {
    create_on(
        home,
        events,
        request,
        crate::route::machine::dispatch::unclosing_held,
    )
}

/// [`create`] with a native start runner that reuses the caller's turn.
/// Tests can stand in for the Sandbox's own side here.
pub fn create_on(
    home: &Path,
    events: &mut Events<'_>,
    request: &CreateRequest,
    local_held: crate::route::machine::send::LocalHeld,
) -> Result<Created, SdkRefusal> {
    let name = request.name.as_str();
    layerfs_home::names::SandboxName::parse(name)?;
    if layerfs_home::names::BUILT_IN.contains(&name) {
        return Err(refused(
            "InvalidInput",
            format!("a Sandbox is not named {name}: that names a built-in machine"),
        ));
    }
    if name == layerfs_home::names::HOST_ENVIRONMENT {
        return Err(refused(
            "InvalidInput",
            "a Sandbox is not named host: that names the built-in host environment, which \
             `layerfs workspace mount <project> <branch> --host` mounts in with no create",
        ));
    }
    started_on(
        home,
        events,
        request,
        crate::route::machine::dispatch::unclosing,
        local_held,
    )
}

/// The built-in host environment's record and environment, made once on
/// first use (host mode) on this host's machine: the same start as a
/// Sandbox's, under its reserved name. First mounts take turns on the host
/// machine folder's discovery turn (`serve.lock`, held across the whole
/// create; another call or process waits for it like any discovery turn,
/// `Busy` past its 60 s): the one that finds no record creates it, and the
/// others, which found it missing or still being created, wait for that
/// create and find it made. Nothing is tried twice; a create that failed
/// or is uncertain is destroyed and started again by `started_on`.
pub fn ensure_host(
    home: &Path,
    events: &mut Events<'_>,
    local: crate::route::machine::send::Local,
) -> Result<(), SdkRefusal> {
    let name = layerfs_home::names::HOST_ENVIRONMENT;
    let made = record::SandboxRecord::read(home, name)?;
    if made.as_ref().is_some_and(|record| record.id().is_some()) {
        return Ok(());
    }
    let turn = paths::machine_dir(home, layerfs_home::names::HOST_MACHINE);
    disk::private_dir(&turn)?;
    let _turn = layerfs_store::data::project::record::discovery::guard(&turn)?;
    if record::SandboxRecord::read(home, name)?.is_some_and(|r| r.id().is_some()) {
        return Ok(());
    }
    let request = CreateRequest {
        name: name.to_owned(),
        ..CreateRequest::default()
    };
    match started_on(
        home,
        events,
        &request,
        local,
        crate::route::machine::dispatch::unclosing_held,
    ) {
        Err(refusal) if refusal.code == "Exists" => Ok(()),
        started => started.map(drop),
    }
}

/// [`create_on`] past its name checks.
fn started_on(
    home: &Path,
    events: &mut Events<'_>,
    request: &CreateRequest,
    local: crate::route::machine::send::Local,
    local_held: crate::route::machine::send::LocalHeld,
) -> Result<Created, SdkRefusal> {
    let home = home.to_path_buf();
    let name = request.name.as_str();
    let named = request.machine.as_deref().filter(|m| !m.is_empty());
    // `<name>.root` in the run folder is Sandbox `<name>`'s private root
    if name.ends_with(".root") {
        return Err(refused(
            "InvalidInput",
            format!(
                "a Sandbox is not named {name}: a name ending in `.root` is the run folder's \
                 name for another Sandbox's private root"
            ),
        ));
    }
    if let Some(k) = request.workspaces {
        workspaces_bound(i64::from(k))?;
    }
    let machine = named.unwrap_or(layerfs_home::names::HOST_MACHINE);
    #[cfg(feature = "machine")]
    layerfs_machine::settle_dead(&home, machine)?;
    let dir = paths::sandbox_dir(&home, name);
    let turn = record::discovery::guard(&dir)?;
    let record = prepare_claim(
        &home, events, &dir, machine, request, local, local_held, &turn,
    )?;
    // a worker keeps its own record of the Sandbox: it is sent the machine
    // and generation minted here, which the mounts it places then carry
    let place = (record.generation()).map(|g| (machine.to_owned(), g.to_owned()));
    let asked = Asked {
        call: Call::Create {
            platform: None,
            place,
        },
        message: Message::Absent,
        image: request.image.clone(),
        start: Some((0, 1)),
        project: None,
        scope: None,
    };
    let started = crate::route::machine::send::on_machine_guarded(
        &home,
        events,
        &record,
        asked,
        local,
        Some(local_held),
        &turn,
    )
    .map(|value| Started::read(&value));
    let _lock = layerfs_home::lock::home::take(&home)?;
    let sandbox = record::lock(&home, name)?;
    // Read again: on `native` the Sandbox's own side added to the record.
    // Once a new runtime started, a missing caller record or a failed final
    // write is not permission to leave that runtime orphaned.
    let current = match SandboxRecord::read(&home, name) {
        Ok(current) => current,
        Err(refusal) => {
            if started.is_ok() {
                close_started(&home, events, &record, local, local_held, &turn)?;
            }
            return Err(refusal);
        }
    };
    match started {
        Ok(started) => {
            let Some(record) = current else {
                close_started(&home, events, &record, local, local_held, &turn)?;
                return Err(refused(
                    "NoSuchSandbox",
                    format!("Sandbox {name}'s caller record was deleted after it started; its new runtime was closed"),
                ));
            };
            match finish_started(&home, events, request, record.clone(), started) {
                Ok(created) => Ok(created),
                Err(refusal) => {
                    match close_started(&home, events, &record, local, local_held, &turn) {
                        Ok(()) => Err(refusal),
                        Err(close) => Err(SdkRefusal {
                            message: format!(
                                "{}; closing the runtime it started also failed: {}",
                                refusal.message, close.message
                            ),
                            ..refusal
                        }),
                    }
                }
            }
        }
        Err(refusal) if refusal.code == "Stopped" || refusal.code == "Unknown" => Err(refusal),
        Err(refusal) => {
            // An existing runtime keeps the caller's custody record. Other
            // certain failures before a start free the freshly claimed name.
            if refusal.code != "Exists" {
                remove_folder(&record.dir(&home))?;
            }
            drop(sandbox);
            if refusal.code == "Exists" && refusal.detail.get(FIX).is_none() {
                return Err(with_fix(refusal, crate::status::state::remove_fix(name)));
            }
            Err(doctor_fix(refusal, machine))
        }
    }
}

/// Closes a newly started runtime whose caller could not commit its record.
/// This is one guarded, forced close, never a retry: an uncertain close keeps
/// its refusal and the original finalization error names both failures.
fn close_started(
    home: &Path,
    events: &mut Events<'_>,
    record: &SandboxRecord,
    local: crate::route::machine::send::Local,
    local_held: crate::route::machine::send::LocalHeld,
    turn: &layerfs_store::data::project::record::discovery::Guard,
) -> Result<(), SdkRefusal> {
    crate::route::machine::send::on_machine_guarded(
        home,
        events,
        record,
        Call::Close {
            force: true,
            held: None,
        },
        local,
        Some(local_held),
        turn,
    )
    .map(drop)
}

/// Claims a fresh generation after proving any incomplete prior runtime was
/// destroyed. A started record remains an ordinary name collision.
#[allow(clippy::too_many_arguments)]
fn prepare_claim(
    home: &Path,
    events: &mut Events<'_>,
    dir: &Path,
    machine: &str,
    request: &CreateRequest,
    local: crate::route::machine::send::Local,
    local_held: crate::route::machine::send::LocalHeld,
    turn: &layerfs_store::data::project::record::discovery::Guard,
) -> Result<SandboxRecord, SdkRefusal> {
    let name = request.name.as_str();
    let existing = {
        let _lock = layerfs_home::lock::home::take(home)?;
        admit_target(home, machine)?;
        SandboxRecord::read(home, name)?
    };
    match (dir.exists(), existing) {
        (true, None) => remove_folder(dir)?,
        (_, Some(existing)) => {
            if existing.id().is_some() || existing.outdated() || existing.retired() {
                return Err(refused("Exists", format!("a Sandbox named {name} exists")));
            }
            destroy_incomplete(home, events, dir, &existing, local, local_held, turn)?;
        }
        (false, None) => {}
    }

    let _lock = layerfs_home::lock::home::take(home)?;
    admit_target(home, machine)?;
    let record = SandboxRecord::creating(home, name, machine, request.workspaces)?;
    disk::private_dir(dir)?;
    let claimed = record::lock(home, name).and_then(|_sandbox| record.write(home));
    if let Err(refusal) = claimed {
        remove_folder(dir)?;
        return Err(refusal);
    }
    Ok(record)
}

fn admit_target(home: &Path, machine: &str) -> Result<(), SdkRefusal> {
    layerfs_machine::record::machine::MachineRecord::admit_host(home, machine)?;
    #[cfg(not(feature = "machine"))]
    if layerfs_machine::record::machine::MachineRecord::read(home, machine)?.is_none() {
        return Err(refused("NotFound", format!("no machine named {machine}")));
    }
    #[cfg(feature = "machine")]
    layerfs_machine::machine_of(home, machine)?;
    Ok(())
}

/// Destroys the runtime an id-less caller record may have left on its
/// machine. Process/environment records are the local custody proof; a
/// worker is always asked because its own record is the remote proof.
fn destroy_incomplete(
    home: &Path,
    events: &mut Events<'_>,
    dir: &Path,
    record: &SandboxRecord,
    local: crate::route::machine::send::Local,
    local_held: crate::route::machine::send::LocalHeld,
    turn: &layerfs_store::data::project::record::discovery::Guard,
) -> Result<(), SdkRefusal> {
    if layerfs_machine::runs_here(home, record.machine()).unwrap_or(false) {
        let recorded = crate::record::discovery::started(dir)?.is_some()
            || crate::lifecycle::destroy::in_progress(dir)?;
        if recorded {
            let host = crate::lifecycle::force_remove::local_host(home, record.name())?;
            crate::lifecycle::serve::close_held(&host, false, &[], &IncompleteDrain, dir, turn)?;
        } else {
            remove_folder(dir)?;
        }
        return Ok(());
    }
    match crate::route::machine::send::on_machine_guarded(
        home,
        events,
        record,
        Call::Close {
            force: false,
            held: None,
        },
        local,
        Some(local_held),
        turn,
    ) {
        Ok(_) => {}
        Err(refusal) if refusal.code == "NoSuchSandbox" => {}
        Err(refusal) => return Err(refusal),
    }
    remove_folder(dir)
}

/// Non-force close refuses while any Workspace or command remains, so an
/// incomplete create has no Workspace to drain.
struct IncompleteDrain;

impl crate::lifecycle::serve::WorkspaceDrain for IncompleteDrain {
    fn drain(
        &self,
        _host: &crate::route::machine::Host,
        _path: &str,
        _turn: &layerfs_store::data::project::record::discovery::Guard,
    ) {
        unreachable!("a non-force close drains only after admitting no active Workspace")
    }
}

fn finish_started(
    home: &Path,
    events: &mut Events<'_>,
    request: &CreateRequest,
    record: SandboxRecord,
    started: Started,
) -> Result<Created, SdkRefusal> {
    let record = record.with_workspaces(request.workspaces).started(&started);
    record.write(home)?;
    record::drop_retired(home, &record);
    events.phase("start", Some(1), Some(1), Vec::new());
    Ok(Created { record })
}

fn doctor_fix(refusal: SdkRefusal, machine: &str) -> SdkRefusal {
    let start_failed = public_code(&refusal.code) == "Failed" && refusal.detail.get(FIX).is_none();
    match start_failed {
        true => with_fix(
            refusal,
            format!(
                "layerfs machine doctor {machine}",
                machine = shell_word(machine)
            ),
        ),
        false => refusal,
    }
}

/// Whether a daemon of the Store of `target` may run on `machine`, the
/// machine of the Sandbox a mount names (records layout 5: checked by the
/// mount that would start it, before any effect). Where a Sandbox of this
/// Store's kind may run is the support table's answer, word for word (#535
/// §7.3); a PostgreSQL Store's daemon runs only on a machine attached to it
/// (`store.attach`); a sqlite Store's only on the machine holding its file.
pub fn store_allowed(
    home: &Path,
    machine: &str,
    target: &layerfs_store::admin::route::resolve::Target,
) -> Result<(), SdkRefusal> {
    use layerfs_store::admin::record::store::StoreRef;
    #[cfg(feature = "machine")]
    {
        use layerfs_machine::platform::{sandbox_allowed, HostOs};
        let platform = layerfs_machine::machine_of(home, machine)?.platform()?;
        sandbox_allowed(platform, HostOs::current(), target.store_ref.kind()).map_err(
            |reason| {
                refused(
                    "Unsupported",
                    format!(
                        "a daemon of {} Store {} cannot run on machine {machine} ({}): {reason}",
                        target.store_ref.kind().as_str(),
                        target.store,
                        platform.name()
                    ),
                )
            },
        )?;
    }
    #[cfg(not(feature = "machine"))]
    let _ = home;
    match target.store_ref {
        StoreRef::Postgres { .. } if !target.record.is_attached(machine) => {
            let refusal = refused(
                "InvalidInput",
                format!(
                    "machine {machine} is not attached to PostgreSQL Store {}",
                    target.store
                ),
            );
            let attach = format!(
                "layerfs store attach {} --machine {}",
                shell_word(&target.store),
                shell_word(machine)
            );
            Err(with_fix(refusal, attach))
        }
        StoreRef::Sqlite { .. } => {
            let store_machine = target.store_ref.machine()?;
            match store_machine == machine {
                true => Ok(()),
                false => Err(refused(
                    "Unsupported",
                    format!(
                        "Store {} is on machine {store_machine}; its Workspaces mount in a Sandbox there (`store move` moves the Store)",
                        target.store
                    ),
                )),
            }
        }
        _ => Ok(()),
    }
}

/// Removes a Sandbox's folder; one its own side removed already is gone.
/// Refuses `Busy`, before anything is removed, while a mount is left under
/// Sandbox folder `dir`: a process Sandbox's Workspaces are mounted in its
/// `workspaces` (#846), and removing the folder through a live mount would
/// delete their files. Its stop detaches them; one left (a stop that could
/// not) is named with the line that forces it off. A table that cannot be
/// read refuses too.
pub fn unmounted(dir: &Path) -> Result<(), SdkRefusal> {
    let points = crate::spawn::mounts_under(dir).map_err(layerfs_home::reply::outcome::failed)?;
    if points.is_empty() {
        return Ok(());
    }
    let shown: Vec<String> = points.iter().map(|p| p.display().to_string()).collect();
    let refusal = layerfs_home::reply::outcome::refused(
        "Busy",
        format!(
            "Sandbox folder {} still has mounted Workspaces ({}); nothing was removed",
            dir.display(),
            shown.join(", ")
        ),
    );
    Err(layerfs_home::reply::outcome::with_fix(
        refusal,
        format!("umount -f {}", shown.join(" ")),
    ))
}

pub fn remove_folder(dir: &Path) -> Result<(), SdkRefusal> {
    unmounted(dir)?;
    match std::fs::remove_dir_all(dir) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(layerfs_home::reply::outcome::failed(error))
        }
        _ => {
            layerfs_home::record::generation::moved_above(dir);
            Ok(())
        }
    }
}
