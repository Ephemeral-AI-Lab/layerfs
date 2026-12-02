//! `sandbox.create`: the name claimed under the home lock with the create's
//! `op` intent (#536 §7.1), the Sandbox's environment started on its
//! machine (records layout 4: bound to no project, no daemon yet), and its
//! result recorded with the intent dropped in one write. Its progress is
//! the image copy's phases when it names an image, then `start`.
use super::super::record::{self, SandboxRecord};
use crate::route::machine::send::{on_machine, Asked};
use crate::route::machine::{Call, Message, Started};
use layerfs_home::disk;
use layerfs_home::disk::paths;
use layerfs_home::record::intent::Op;
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::shell_word;
use layerfs_home::reply::outcome::{public_code, refused, with_fix, FIX};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;

/// The build this library was compiled from, as the API layer names it: the
/// executor probe compares a candidate CLI's `layerfs --version --json` with
/// it before a scan is spawned from this process (#848 §7.11). The type is
/// this crate's own, so the API layer maps its build into it and this crate
/// never names an API type.
#[derive(Clone, Debug, Default)]
pub struct BuildId {
    /// The commit, empty when the build named none.
    pub commit: Option<String>,
    /// Whether the built tree was dirty.
    pub dirty: bool,
}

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
    /// This build's identity, for the trigger's executor probe; `None` (the
    /// host environment's own create, and a caller that names no build)
    /// starts no scan when the executor is a `PATH` candidate.
    pub build: Option<BuildId>,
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
        crate::route::machine::dispatch::unclosing,
    )
}

/// [`create`], whose start runs through `local` on a machine whose calls
/// run in this process (`crate::route::machine::dispatch::unclosing` in [`create`]; a test may
/// stand in for the Sandbox's own side there).
pub fn create_on(
    home: &Path,
    events: &mut Events<'_>,
    request: &CreateRequest,
    local: crate::route::machine::send::Local,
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
    started_on(home, events, request, local, Trigger::Create)
}

/// The built-in host environment's record and environment, made once on
/// first use (host mode) on this host's machine: the same start as a
/// Sandbox's, under its reserved name. First mounts take turns on the host
/// machine folder's discovery turn (`serve.lock`, held across the whole
/// create; another call or process waits for it like any discovery turn,
/// `Busy` past its 60 s): the one that finds no record creates it, and the
/// others, which found it missing or still being created, wait for that
/// create and find it made. Nothing is tried twice; a create that failed
/// or is uncertain is the mount's `free` to refuse.
pub fn ensure_host(
    home: &Path,
    events: &mut Events<'_>,
    local: crate::route::machine::send::Local,
) -> Result<(), SdkRefusal> {
    let name = layerfs_home::names::HOST_ENVIRONMENT;
    let made = record::SandboxRecord::read(home, name)?;
    if made.is_some_and(|record| record.free().is_ok()) {
        return Ok(());
    }
    let turn = paths::machine_dir(home, layerfs_home::names::HOST_MACHINE);
    disk::private_dir(&turn)?;
    let _turn = layerfs_store::data::project::record::discovery::guard(&turn)?;
    if record::SandboxRecord::read(home, name)?.is_some() {
        return Ok(());
    }
    let request = CreateRequest {
        name: name.to_owned(),
        ..CreateRequest::default()
    };
    match started_on(home, events, &request, local, Trigger::Host) {
        Err(refusal) if refusal.code == "Exists" => Ok(()),
        started => started.map(drop),
    }
}

/// Who calls [`started_on`]: a `sandbox create`, design D's opportunistic
/// trigger point (#848 §6.1), or the built-in host environment's first use
/// ([`ensure_host`], host mode), which must not claim a spawn window and must
/// not spawn (§6.4): a first mount is not a `sandbox create`, so it must not
/// write a trigger line or make the number of scans depend on mounts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Trigger {
    /// A `sandbox create`: claims the window and starts one detached scan.
    Create,
    /// Host mode ([`ensure_host`]): no claim, no spawn, no `left` line.
    Host,
}

/// [`create_on`] past its name checks; `trigger` says whether this start fires
/// design D's trigger (a `sandbox create`) or is host mode's (it does not).
fn started_on(
    home: &Path,
    events: &mut Events<'_>,
    request: &CreateRequest,
    local: crate::route::machine::send::Local,
    trigger: Trigger,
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
    // design D (#848 §5.B): claim the spawn window and start one detached
    // `sandbox gc --trigger`; this call never scans and never waits for it.
    // Host mode (§6.4) is not a trigger point: no claim, no spawn, no `left`.
    if trigger == Trigger::Create {
        crate::lifecycle::trigger::opportunistic(&home, name, true, request.build.as_ref());
    }
    let _lock = layerfs_home::lock::home::take(&home)?;
    let machine = named.unwrap_or(layerfs_home::names::HOST_MACHINE);
    layerfs_machine::record::machine::MachineRecord::admit_host(&home, machine)?;
    #[cfg(not(feature = "machine"))]
    if layerfs_machine::record::machine::MachineRecord::read(&home, machine)?.is_none() {
        return Err(refused("NotFound", format!("no machine named {machine}")));
    }
    #[cfg(feature = "machine")]
    layerfs_machine::machine_of(&home, machine)?;
    // claim the name across the home (one folder per name) with the
    // create's intent: while its process lives, every other operation on
    // the Sandbox is refused `Busy`
    let dir = paths::sandbox_dir(&home, name);
    if dir.exists() {
        return Err(refused("Exists", format!("a Sandbox named {name} exists")));
    }
    let op = Op::begin("sandbox.create", "claim", SdkValue::Null)?;
    let record = SandboxRecord::creating(&home, name, machine, request.workspaces, &op)?;
    disk::private_dir(&dir)?;
    let claimed = record::lock(&home, name).and_then(|_sandbox| record.write(&home));
    if let Err(refusal) = claimed {
        // the folder this call made holds no record: the name stays free
        remove_folder(&dir)?;
        return Err(refusal);
    }
    drop(_lock);
    let op = op.at("start");
    {
        let _sandbox = record::lock(&home, name)?;
        record.clone().with_op(&op).write(&home)?;
    }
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
    let started =
        on_machine(&home, events, &record, asked, local).map(|value| Started::read(&value));
    let _lock = layerfs_home::lock::home::take(&home)?;
    let sandbox = record::lock(&home, name)?;
    // read again: on `native` the Sandbox's own side added to the record
    let record = SandboxRecord::read(&home, name)?.unwrap_or(record);
    match started {
        Ok(started) => {
            let record = record.started(&started);
            record.write(&home)?;
            // the started record's newer generation proves the retired one's
            // mounts dead by itself: the name's older tombstone goes
            record::drop_retired(&home, &record);
            events.phase("start", Some(1), Some(1), Vec::new());
            Ok(Created { record })
        }
        // its outcome is not known: the intent stays, uncertain, until
        // `sandbox.remove` clears it
        Err(refusal) if refusal.code == "Unknown" => {
            let op = op.as_uncertain();
            record.with_op(&op).write(&home)?;
            op.log_uncertain(&home, "sandbox", name, &refusal.message);
            Err(refusal)
        }
        // a start that failed is the machine's to explain: its doctor is
        // the fix unless the refusal names a closer one
        Err(refusal) => {
            remove_folder(&record.dir(&home))?;
            drop(sandbox);
            let start_failed =
                public_code(&refusal.code) == "Failed" && refusal.detail.get(FIX).is_none();
            Err(match start_failed {
                true => with_fix(
                    refusal,
                    format!(
                        "layerfs machine doctor {machine}",
                        machine = shell_word(machine)
                    ),
                ),
                false => refusal,
            })
        }
    }
}

/// Whether a daemon of the Store of `target` may run on `machine`, the
/// machine of the Sandbox a mount names (records layout 4: checked by the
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
