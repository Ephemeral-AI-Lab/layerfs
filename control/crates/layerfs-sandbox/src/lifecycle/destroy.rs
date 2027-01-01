//! Sandbox and daemon destruction under the beside-folder discovery guard.
//!
//! Validation of each target's environment, daemon and Workspace records
//! precedes every effect. Once runtime death is established, its run folder and
//! private root go before the binding-scoped Store rows. The tombstone and record
//! folder go last. Every retry re-reads the persisted Workspace records, so a
//! crash after any completed Store prefix cannot lose the remaining bindings.
use crate::lifecycle::mount_intents::{recorded_bound, Bound};
use crate::record::reopen::{Recorded, RecordedDaemon};
use crate::record::DaemonRecord;
use crate::route::machine::Host;
use layerfs_home::reply::outcome::{failed, refused};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_protocol::StoreKind;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// How runtime death is established before Store rows may be discarded.
pub enum Runtime {
    /// Stop this exact recorded environment, waiting this many seconds where
    /// the backend has a graceful phase. Namespaces always use cgroup.kill and
    /// prove `cgroup.populated == 0`; process mode keeps TERM then KILL.
    Stop(u16),
    /// A previous reopen proved the environment gone. Delete its stopped
    /// runtime when `stopped`; otherwise only its owned run tree needs removal.
    Gone { stopped: bool },
}

/// Cleanup results, without the caller's policy or answer wording.
pub struct Destroyed {
    /// Rows that remain, and a tombstone that could not be written.
    pub left: Vec<SdkValue>,
    /// PostgreSQL bindings the executing side could not dial, grouped by Store.
    pub ending: Vec<(String, Vec<Bound>)>,
}

pub(super) struct Target {
    pub(super) record: DaemonRecord,
    pub(super) owner: RecordedDaemon,
    pub(super) running: bool,
}

/// Admission fixes the targets. A drain can retire a whole daemon, but
/// cannot authorize a new one or erase our pending Store cleanup.
pub(super) struct Validated {
    pub(super) environment: DaemonRecord,
    environment_handle: Recorded,
    pub(super) daemons: BTreeMap<String, Target>,
    pub(super) bound: BTreeMap<String, Vec<Bound>>,
    /// The environment record is already deleted: the marker a validated
    /// attempt wrote before its first effect is the resume authority.
    resume: bool,
}

/// The environment record a validated attempt persists before its first
/// effect; a retry whose environment record is already deleted resumes from
/// it (the record goes only after the runtime stop, so its absence with the
/// marker present proves that stop happened).
fn marker(directory: &Path) -> std::path::PathBuf {
    directory.join("destroying.json")
}

/// Whether a validated destroy is interrupted between removal of
/// `record.json` and removal of the rest of its folder. A readable marker that
/// decodes as the saved environment, with no started record left, is the
/// resume authority; an absent or undecodable marker is not.
pub fn in_progress(directory: &Path) -> Result<bool, SdkRefusal> {
    if crate::record::discovery::started(directory)?.is_some() {
        return Ok(false);
    }
    Ok(layerfs_home::record::file::read_record(&marker(directory))?
        .as_ref()
        .and_then(DaemonRecord::decode)
        .is_some())
}

/// Resumes an interrupted final folder deletion. The marker plus the missing
/// environment record proves that the runtime stop completed, so this uses
/// the stopped-runtime deletion semantics and re-reads every surviving
/// Workspace record for Store cleanup.
pub fn resume(host: &Host, directory: &Path) -> Result<Destroyed, SdkRefusal> {
    destroy(host, directory, Runtime::Gone { stopped: true })
}

/// An unrecorded daemon has no discovery records to enumerate its Workspaces.
/// Its per-Workspace overlay is therefore mandatory custody evidence: every
/// mount copies `overlay/template.sqlite` to its own namespace database. Any
/// other overlay entry, an unreadable overlay directory, or a mount under the
/// daemon folder prevents both signalling and deletion. Check again after
/// death to close the admission race before removing the folder.
fn prove_unrecorded_empty(daemon: &crate::Daemon) -> Result<(), SdkRefusal> {
    let directory = daemon.directory();
    let unknown = || {
        refused(
            "Busy",
            format!(
                "unrecorded daemon folder {} cannot prove that it holds no Workspace mount or binding; the folder was kept",
                directory.display()
            ),
        )
    };
    let overlay = directory.join("overlay");
    match std::fs::read_dir(&overlay) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry.map_err(failed)?;
                if entry.file_name() != "template.sqlite" {
                    return Err(unknown());
                }
            }
        }
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && daemon.process().is_none_or(|process| process.gone()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(unknown()),
        Err(error) => return Err(failed(error)),
    }
    if !crate::spawn::mounts_under(directory)
        .map_err(failed)?
        .is_empty()
    {
        return Err(unknown());
    }
    Ok(())
}

/// End one exact daemon. Its mounts may only be cleared after Stop succeeds.
/// A stopped handle is supplied only after the backend proved death.
fn retire_daemon(
    mut daemon: crate::Daemon,
    grace: Option<u16>,
    before_delete: impl FnOnce(&crate::Daemon) -> Result<(), SdkRefusal>,
) -> Result<(), SdkRefusal> {
    if let Some(seconds) = grace {
        daemon
            .stop(seconds)
            .map_err(crate::route::daemon::refusal::wire)?;
    }
    if daemon.process().is_some_and(|process| !process.gone()) {
        return Err(refused(
            "Busy",
            "daemon exit could not be confirmed; cleanup can be retried",
        ));
    }
    before_delete(&daemon)?;
    daemon.delete().map_err(crate::route::daemon::refusal::wire)
}

pub(crate) fn unrecorded(daemon: crate::Daemon, grace: u16) -> Result<(), SdkRefusal> {
    prove_unrecorded_empty(&daemon)?;
    retire_daemon(daemon, Some(grace), prove_unrecorded_empty)
}

pub(crate) fn orphan(
    mut found: Vec<layerfs_os::process::LocalProcess>,
    make: impl FnOnce(
        Option<layerfs_os::process::LocalProcess>,
    ) -> Result<crate::Daemon, crate::RuntimeError>,
) -> Result<(), crate::RuntimeError> {
    if found.len() > 1 {
        return Err(crate::RuntimeError::Protocol(
            "multiple unrecorded daemon processes name one setup; none was signalled or deleted",
        ));
    }
    unrecorded(make(found.pop())?, 5)
        .map_err(|e| crate::RuntimeError::Io(std::io::Error::other(e.message)))
}

fn run_cleanup_refusal(left: Vec<SdkValue>) -> SdkRefusal {
    let mut refusal = refused(
        "Failed",
        "Sandbox runtime roots could not all be removed; Store bindings and records were kept for retry",
    );
    refusal.detail = SdkValue::map([("left", SdkValue::List(left))]);
    refusal
}

/// A folder name and the record inside it must agree before either can
/// authorize stopping a daemon or releasing that Store's bindings.
fn daemon_record(directory: &Path, store: &str) -> Result<DaemonRecord, SdkRefusal> {
    crate::record::discovery::daemon_record(directory, store)
        .map_err(|why| refused("Busy", why.message))?
        .filter(|record| record.store() == Some(store))
        .ok_or_else(|| refused("Busy", format!("cannot verify the daemon of Store {store}")))
}

fn environment(directory: &Path, id: &str) -> Result<(DaemonRecord, bool), SdkRefusal> {
    if let Some(current) = crate::record::discovery::started(directory)? {
        return Ok((current, false));
    }
    layerfs_home::record::file::read_record(&marker(directory))?
        .as_ref()
        .and_then(DaemonRecord::decode)
        .map(|saved| (saved, true))
        .ok_or_else(|| {
            refused(
                "NoSuchSandbox",
                format!("no Sandbox {id} runs on this machine"),
            )
        })
}

pub(super) fn validate(host: &Host, directory: &Path) -> Result<Validated, SdkRefusal> {
    let id = host.sandbox()?;
    let (environment, resume) = environment(directory, id)?;
    // Validate the environment before reading any effect-bearing owner.
    let environment_handle = crate::record::reopen::recorded(host, id, &environment)?;
    let mut daemons = BTreeMap::new();
    for store in crate::record::discovery::daemon_stores(directory)? {
        let record = daemon_record(directory, &store)?;
        let owner = crate::record::reopen::recorded_daemon(host, id, &record)?;
        let running = owner.running()?;
        daemons.insert(
            store,
            Target {
                record,
                owner,
                running,
            },
        );
    }
    let mut bound = BTreeMap::<String, Vec<Bound>>::new();
    let workspace = directory.join("workspace");
    if workspace.exists() {
        for entry in std::fs::read_dir(&workspace).map_err(failed)? {
            let entry = entry.map_err(failed)?;
            if entry.file_type().map_err(failed)?.is_dir()
                || entry.path().extension().and_then(|s| s.to_str()) != Some("json")
            {
                continue;
            }
            let file = entry.path();
            let record = crate::record::WorkspaceRecord::read(&file)?.ok_or_else(|| {
                refused(
                    "InvalidInput",
                    format!(
                        "Workspace record {} disappeared during validation",
                        file.display()
                    ),
                )
            })?;
            let path = layerfs_home::reply::values::required(record.path(), "path")?.to_owned();
            let store = layerfs_home::reply::values::required(record.store(), "store")?.to_owned();
            bound.entry(store).or_default().push(Bound {
                path,
                bound: recorded_bound(&record),
            });
        }
    }
    Ok(Validated {
        environment,
        environment_handle,
        daemons,
        bound,
        resume,
    })
}

/// Stops and deletes the environment and every recorded daemon, removes the
/// owned run tree, discards exactly the persisted Workspace bindings, then
/// removes the record folder.
pub fn destroy(host: &Host, directory: &Path, runtime: Runtime) -> Result<Destroyed, SdkRefusal> {
    finish(host, directory, runtime, validate(host, directory)?)
}

/// Draining may retire Workspace records. Keep their exact pre-drain bindings,
/// and never transfer a close to a replacement that reused the Sandbox name.
pub(super) fn finish_close(
    host: &Host,
    directory: &Path,
    mut validated: Validated,
    grace: u16,
) -> Result<Destroyed, SdkRefusal> {
    let (current, resume) = environment(directory, host.sandbox()?)?;
    if current != validated.environment {
        return Err(refused("Busy", "Sandbox changed during close"));
    }
    // A Workspace unmount may reclaim its dead daemon under this same
    // guard. Skip a completed reclaim, never a damaged or replaced record.
    for (store, target) in std::mem::take(&mut validated.daemons) {
        let dir = crate::record::discovery::daemon_dir(directory, &store);
        if !dir.try_exists().map_err(failed)? && !target.owner.running()? {
            continue;
        }
        if daemon_record(directory, &store)? != target.record {
            return Err(refused("Busy", "daemon changed during close"));
        }
        validated.daemons.insert(store, target);
    }
    validated.resume = resume;
    let runtime = if resume {
        Runtime::Gone { stopped: true }
    } else {
        Runtime::Stop(grace)
    };
    finish(host, directory, runtime, validated)
}

fn finish(
    host: &Host,
    directory: &Path,
    runtime: Runtime,
    validated: Validated,
) -> Result<Destroyed, SdkRefusal> {
    let id = host.sandbox()?;
    // No command starts from here, and none that runs outlives its Workspace.
    // A resumed attempt did this before its first effect.
    if !validated.resume {
        if let Err(why) = crate::exec::settle::cancel_all(directory, None) {
            // On macOS a killed command that waits on a dead daemon's mount
            // ends only once the mount is gone. One that was not killed would
            // take the bare folder for its Workspace: then the mount stays.
            let mut cleared = false;
            if cfg!(target_os = "macos") && why.message == crate::runtime::stop::STUCK {
                for (store, target) in &validated.daemons {
                    if !target.owner.running()? {
                        clear_mounts(id, directory, store)?;
                        cleared = true;
                    }
                }
            }
            if !cleared {
                return Err(why);
            }
            crate::exec::settle::cancel_all(directory, None)?;
        }
    }
    let mut bindings = validated.bound;
    // Never feed retired paths into a drain. A replacement can own the name.
    for store in validated.daemons.keys() {
        for retired in crate::record::unmount_guard::retired_by(directory, store)? {
            bindings
                .entry(store.clone())
                .or_default()
                .extend(retired.intent);
        }
    }
    if !validated.resume {
        layerfs_home::record::file::write_entity(
            &marker(directory),
            &validated.environment.to_record(),
        )?;
    }
    stage("destroy:Validated");

    let grace = match runtime {
        Runtime::Stop(grace) => {
            if let Some(mut owner) = validated.environment_handle.stop_handle()? {
                owner
                    .stop(grace)
                    .map_err(crate::route::daemon::refusal::wire)?;
            }
            grace
        }
        Runtime::Gone { .. } => 5,
    };
    // Only errors after this point carry proof that the runtime has stopped.
    let result = (|| {
        stage("destroy:AfterKill");
        for target in validated.daemons.into_values() {
            let recorded = target.owner;
            let (daemon, stop) = match recorded.for_close()? {
                Some(live) => (live, Some(grace)),
                None => (recorded.stopped(), None),
            };
            retire_daemon(daemon, stop, |_| Ok(()))?;
        }
        // A resumed attempt already deleted the environment record; its run tree
        // and private root are still removed by `close_run` below.
        let delete_environment =
            !validated.resume && !matches!(runtime, Runtime::Gone { stopped: false });
        if delete_environment {
            if let Some(mut owner) = validated.environment_handle.stopped() {
                owner
                    .delete()
                    .map_err(crate::route::daemon::refusal::wire)?;
            }
        }
        // Also covers a runtime found gone without Delete and a partially deleted
        // private root. Ownership markers keep unrelated Sandboxes untouched.
        let swept = crate::record::sweep::close_run(&host.home, directory, &validated.environment);
        if !swept.failed.is_empty() {
            let left = swept
                .failed
                .into_iter()
                .map(|(path, why)| {
                    SdkValue::text(format!(
                        "runtime root {} was not removed: {why}",
                        path.display()
                    ))
                })
                .collect();
            return Err(run_cleanup_refusal(left));
        }
        stage("destroy:AfterRunDeletion");

        let mut left = Vec::new();
        let mut ending = Vec::new();
        // Includes Workspace-only Stores and the caller's live bindings.
        for (store, bound) in bindings {
            if bound.is_empty() {
                continue;
            }
            let selected = host.select(&store, "");
            let pg = selected
                .as_ref()
                .ok()
                .and_then(|selected| selected.store_record.as_ref())
                .is_some_and(|record| record.kind().ok() == Some(StoreKind::Postgresql));
            match (selected, pg) {
                (Ok(selected), true) if selected.postgresql.is_none() => {
                    let why = "no URL of the PostgreSQL Store this machine can dial was resolved";
                    let (handed, unbound): (Vec<_>, Vec<_>) = bound
                        .into_iter()
                        .partition(|workspace| matches!(workspace.bound, Some((_, _))));
                    left.extend(crate::lifecycle::mount_intents::end(Err(why), &unbound));
                    if !handed.is_empty() {
                        ending.push((store, handed));
                    }
                }
                (Ok(selected), _) => {
                    left.extend(crate::lifecycle::mount_intents::end(
                        Ok(&selected.open_args()),
                        &bound,
                    ));
                }
                (Err(refusal), _) => left.extend(crate::lifecycle::mount_intents::end(
                    Err(refusal.message.as_str()),
                    &bound,
                )),
            }
            stage("destroy:StoreDiscarded");
        }
        stage("destroy:AfterDiscard");

        let unretired = match crate::record::SandboxRecord::read(&host.home, id) {
            Ok(Some(record)) => crate::record::retire(&host.home, &record).err(),
            Ok(None) => None,
            Err(refusal) => Some(refusal),
        }
        .map(|refusal| crate::lifecycle::serve::not_retired(id, &refusal.message));
        left.extend(unretired);
        crate::lifecycle::create::unmounted(directory)?;
        crate::lifecycle::registry::forget(directory)?;
        stage("destroy:BeforeRecordsDeletion");
        // Keep the public name resolvable until all payloads are gone.
        // Recursive deletion alone gives no ordering guarantee.
        let resume = marker(directory);
        let record = directory.join("record.json");
        for entry in std::fs::read_dir(directory).map_err(failed)? {
            let entry = entry.map_err(failed)?;
            let path = entry.path();
            if path == resume || path == record {
                continue;
            }
            if entry.file_type().map_err(failed)?.is_dir() {
                std::fs::remove_dir_all(&path).map_err(failed)?;
            } else {
                std::fs::remove_file(&path).map_err(failed)?;
            }
        }
        if !validated.resume {
            std::fs::remove_file(record).map_err(failed)?;
            stage("destroy:RecordDeleted");
        }
        std::fs::remove_file(resume).map_err(failed)?;
        match std::fs::remove_dir(directory) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(failed(error)),
        }
        layerfs_home::record::generation::moved_above(directory);
        stage("destroy:AfterRecordsDeletion");
        Ok(Destroyed { left, ending })
    })();
    result.map_err(|mut refusal: SdkRefusal| {
        refusal.detail = layerfs_home::disk::with_field(
            refusal.detail,
            crate::lifecycle::force_remove::RUNTIME_STOPPED,
            SdkValue::Bool(true),
        );
        refusal
    })
}

/// Clears the mounts a gone daemon of Store `store` left in this kernel's
/// table. Answers those that are in the Sandbox's own, which stay.
fn clear_mounts(id: &str, directory: &Path, store: &str) -> Result<Vec<PathBuf>, SdkRefusal> {
    let records = crate::record::discovery::workspaces(directory)?;
    let points: Vec<_> = records
        .iter()
        .filter(|(_, workspace)| workspace.store() == Some(store))
        .filter(|(_, workspace)| !crate::record::discovery::used_since(&records, workspace))
        .filter_map(|(_, workspace)| workspace.path().map(PathBuf::from))
        .collect();
    if !cfg!(target_os = "macos") && !crate::record::built_ins::is_host(id) {
        return Ok(points);
    }
    crate::Daemon::clear_mounts(&points, Some(&directory.join("workspaces"))).map_err(|error| {
        refused(
            "Failed",
            format!("clearing the mounts of Sandbox {id}'s daemon of Store {store}: {error}"),
        )
    })?;
    Ok(Vec::new())
}

/// Reclaim exactly one Store. Host mounts can outlive their removed daemon
/// record. Clean those paths without claiming authority over any Store rows.
pub(crate) fn destroy_daemon(
    host: &Host,
    directory: &Path,
    store: &str,
    grace: u16,
) -> Result<Vec<Bound>, SdkRefusal> {
    let id = host.sandbox()?;
    let path = crate::record::discovery::daemon_dir(directory, store).join("record.json");
    let recorded = match std::fs::symlink_metadata(&path) {
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                && crate::record::built_ins::is_host(id) =>
        {
            None
        }
        Ok(meta) if meta.is_file() => {
            let value = daemon_record(directory, store)?;
            // A host record with only process identity can prove death
            // without identifying a run tree. As for a missing host record,
            // clear its stale Workspaces without deleting a run or Store row.
            if crate::record::built_ins::is_host(id)
                && value.directory().is_none()
                && value.to_record().get("directory").is_none()
                && crate::record::discovery::process_gone(&value)
            {
                None
            } else {
                let busy = |why: SdkRefusal| {
                    crate::lifecycle::serve::unreadable_daemon(id, store, value.pid(), &why)
                };
                let owner =
                    crate::record::reopen::recorded_daemon(host, id, &value).map_err(busy)?;
                Some(match owner.for_close().map_err(busy)? {
                    Some(live) => (live, Some(grace)),
                    None => (owner.stopped(), None),
                })
            }
        }
        _ => {
            return Err(refused(
                "Busy",
                format!("cannot verify daemon record {}", path.display()),
            ))
        }
    };
    let workspaces = crate::record::discovery::workspaces(directory)?
        .into_iter()
        .filter(|(_, workspace)| workspace.store() == Some(store))
        .collect::<Vec<_>>();
    for (json, _) in &workspaces {
        crate::record::unmount_guard::in_flight(json)?;
    }
    // No command starts from here. Those that run are stopped once the mounts
    // are cleared: one that waits on a mount of this daemon ends only then.
    // A full disk refuses the mark but must not stop what frees it: `close`
    // marks again, and forgets no Workspace whose mark or stop failed.
    for (json, _) in &workspaces {
        let wsid = crate::record::discovery::commands_id(json);
        let _ = crate::record::exec::mark_closed(directory, wsid);
    }
    let clear = || {
        let points = clear_mounts(id, directory, store)?;
        if !points.is_empty() {
            crate::lifecycle::serve::clear_inside(host, (id, directory), &points).map_err(
                |error| {
                    refused(
                        "Failed",
                        format!(
                            "clearing the mounts of Sandbox {id}'s daemon of Store {store}: {}",
                            error.message
                        ),
                    )
                },
            )?;
        }

        Ok(())
    };
    let handed = if let Some((mut daemon, mut stop)) = recorded {
        let retired = crate::record::unmount_guard::retired_by(directory, store)?;
        // The leader must exit before clear, but a child blocked on its own
        // mount can only exit after clear. Delete then ends the whole group.
        if let (crate::Daemon::Process(local), Some(seconds)) = (&mut daemon, stop) {
            local
                .stop_leader(seconds)
                .map_err(crate::route::daemon::refusal::wire)?;
            stop = None;
        }
        retire_daemon(daemon, stop, |_| clear())?;
        let mut bound = workspaces
            .iter()
            .map(|(file, record)| Bound::from_record(file, record))
            .filter(|workspace| workspace.bound.is_some())
            .collect::<Vec<_>>();
        bound.extend(retired.iter().filter_map(|receipt| receipt.intent.clone()));
        let handed = crate::lifecycle::mount_intents::end_reclaimed(host, store, &bound);
        for receipt in retired {
            receipt.collect()?;
        }
        handed
    } else {
        clear()?;
        Vec::new()
    };
    for (json, _) in &workspaces {
        crate::record::discovery::close(host, directory, json)?;
    }
    crate::lifecycle::registry::forget_daemon(directory, store)?;
    crate::record::discovery::forget_daemon(directory, store)?;
    Ok(handed)
}

/// Explicit records-only removal for an unreadable or retired record. Runtime
/// death is not proven: no signal, run-folder deletion or Store-row discard is
/// permitted here. Only the authorized record folder goes.
pub fn records_only(directory: &Path) -> Result<(), SdkRefusal> {
    crate::lifecycle::create::unmounted(directory)?;
    crate::lifecycle::registry::forget(directory)?;
    match std::fs::remove_dir_all(directory) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(failed(error)),
    }
    layerfs_home::record::generation::moved_above(directory);
    Ok(())
}

/// Failed environment start before a complete record exists: the same kill and
/// delete primitive, with no records or Store rows to process.
pub fn abandon(mut sandbox: Box<crate::Sandbox>) -> Result<(), String> {
    sandbox
        .stop(1)
        .and_then(|()| sandbox.delete())
        .map_err(|error| {
            format!(
                "its runtime {} could not be stopped and removed: {error}",
                sandbox.identity()
            )
        })
}

/// Reaches a deterministic fault point only in the test-only build.
#[cfg(not(feature = "sandbox-fault"))]
pub(crate) fn stage(_point: &str) {}

/// Reaches a deterministic fault point only in the test-only build.
#[cfg(feature = "sandbox-fault")]
pub(crate) fn stage(point: &str) {
    gate::reach(point)
}

/// Test-only Unix-socket fault gate, using the Store gate's environment and
/// wire format. A parked process can be SIGKILLed without sleeps or races.
#[cfg(feature = "sandbox-fault")]
pub mod gate {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    pub const GATE_ENV: &str = "LAYERFS_STAGE_GATE";
    pub const POINT_ENV: &str = "LAYERFS_STAGE_POINT";

    pub fn reach(point: &str) {
        let Some(path) = std::env::var_os(GATE_ENV) else {
            return;
        };
        if !std::env::var(POINT_ENV).is_ok_and(|named| named.split(',').any(|named| named == point))
        {
            return;
        }
        let Ok(mut gate) = UnixStream::connect(path) else {
            return;
        };
        if gate.write_all(format!("{point}\n").as_bytes()).is_err() {
            return;
        }
        let mut reply = [0u8; 1];
        let _ = gate.read(&mut reply);
    }
}
