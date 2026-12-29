//! Sandbox and daemon destruction under the beside-folder discovery guard.
//!
//! Validation of each target's environment, daemon and Workspace records
//! precedes every effect. Once runtime death is established, its run folder and
//! private root
//! go before the binding-scoped Store rows; the retired tombstone and record
//! folder go last. Every retry re-reads the persisted Workspace records, so a
//! crash after any completed Store prefix cannot lose the remaining bindings.
use crate::lifecycle::mount_intents::{recorded_bound, Bound};
use crate::record::DaemonRecord;
use crate::route::machine::Host;
use layerfs_home::reply::outcome::{failed, refused};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_protocol::StoreKind;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The one runtime owned by a destroy attempt. Recorded targets carry their
/// Sandbox discovery context; an unrecorded target owns only the exact daemon
/// returned by backend discovery and has no bindings.
pub enum Target<'a> {
    /// The whole recorded Sandbox, its daemons and Workspace bindings.
    Sandbox {
        host: &'a Host,
        directory: &'a Path,
    },
    /// One recorded Store daemon and only that Store's Workspace bindings.
    Daemon {
        host: &'a Host,
        directory: &'a Path,
        store: &'a str,
    },
    /// A daemon discovered from an unrecorded start folder. Backend discovery
    /// supplies the exact process; the common path alone terminates it.
    Unrecorded { daemon: Box<crate::Daemon> },
}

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

struct Validated {
    environment: DaemonRecord,
    daemons: Vec<(String, DaemonRecord)>,
    bound: BTreeMap<String, Vec<Bound>>,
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
pub fn resume(
    host: &Host,
    directory: &Path,
    extra: &[(String, Vec<Bound>)],
) -> Result<Destroyed, SdkRefusal> {
    destroy(
        Target::Sandbox { host, directory },
        Runtime::Gone { stopped: true },
        extra,
    )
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
                "unrecorded daemon folder {} cannot prove that it holds no Workspace mount or binding; it was neither stopped nor deleted",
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
            if error.kind() == std::io::ErrorKind::NotFound && daemon.process().is_none() => {}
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

/// Stops exactly `target`, proves it dead, deletes its runtime roots and only
/// then ends its recorded bindings. Admission, force and drain policy remain
/// with the caller; migrated removal callers share this one mechanism.
pub fn destroy(
    target: Target<'_>,
    runtime: Runtime,
    extra: &[(String, Vec<Bound>)],
) -> Result<Destroyed, SdkRefusal> {
    match target {
        Target::Sandbox { host, directory } => destroy_sandbox(host, directory, runtime, extra),
        Target::Daemon {
            host,
            directory,
            store,
        } => destroy_daemon(host, directory, store, runtime, extra),
        Target::Unrecorded { mut daemon } => {
            prove_unrecorded_empty(&daemon)?;
            if let Runtime::Stop(grace) = runtime {
                daemon
                    .stop(grace)
                    .map_err(crate::route::daemon::refusal::wire)?;
            }
            prove_unrecorded_empty(&daemon)?;
            daemon
                .delete()
                .map_err(crate::route::daemon::refusal::wire)?;
            Ok(Destroyed {
                left: Vec::new(),
                ending: Vec::new(),
            })
        }
    }
}

fn run_cleanup_refusal(left: Vec<SdkValue>) -> SdkRefusal {
    let mut refusal = refused(
        "Failed",
        "Sandbox runtime roots could not all be removed; Store bindings and records were kept for retry",
    );
    refusal.detail = SdkValue::map([("left", SdkValue::List(left))]);
    refusal
}

fn validate(host: &Host, id: &str, directory: &Path) -> Result<Validated, SdkRefusal> {
    let (environment, resume) = match crate::record::discovery::started(directory)? {
        Some(record) => (record, false),
        None => {
            let resumed = layerfs_home::record::file::read_record(&marker(directory))?
                .as_ref()
                .and_then(DaemonRecord::decode);
            match resumed {
                Some(record) => (record, true),
                None => {
                    return Err(refused(
                        "NoSuchSandbox",
                        format!("no Sandbox {id} runs on this machine"),
                    ))
                }
            }
        }
    };
    // Validate the environment before reading any effect-bearing owner.
    crate::record::reopen::recorded(host, id, &environment)?;
    let mut daemons = Vec::new();
    for store in crate::record::discovery::daemon_stores(directory)? {
        if let Some(record) = crate::record::discovery::daemon_record(directory, &store)? {
            crate::record::reopen::recorded_daemon(host, id, &record)?;
            daemons.push((store, record));
        }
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
        daemons,
        bound,
        resume,
    })
}

/// Stops and deletes the environment and every recorded daemon, removes the
/// owned run tree, discards exactly the persisted Workspace bindings, then
/// removes the record folder. `extra` adds live in-memory bindings for mounted
/// Workspaces whose record write did not complete; persisted records remain
/// the retry authority.
fn destroy_sandbox(
    host: &Host,
    directory: &Path,
    runtime: Runtime,
    extra: &[(String, Vec<Bound>)],
) -> Result<Destroyed, SdkRefusal> {
    let id = host.sandbox()?;
    let mut validated = validate(host, id, directory)?;
    for (store, bound) in extra {
        validated
            .bound
            .entry(store.clone())
            .or_default()
            .extend(bound.iter().cloned());
    }
    if !validated.resume {
        layerfs_home::record::file::write_entity(
            &marker(directory),
            &validated.environment.to_record(),
        )?;
    }
    stage("destroy:Validated");

    let mut runtime_stopped = false;
    let result = (|| {
        let grace = match runtime {
            Runtime::Stop(grace) => {
                if let Some(mut owner) =
                    crate::record::reopen::recorded(host, id, &validated.environment)?.for_stop()?
                {
                    owner
                        .stop(grace)
                        .map_err(crate::route::daemon::refusal::wire)?;
                }
                runtime_stopped = true;
                grace
            }
            Runtime::Gone { .. } => {
                runtime_stopped = true;
                5
            }
        };
        stage("destroy:AfterKill");
        for (_, record) in &validated.daemons {
            let recorded = || crate::record::reopen::recorded_daemon(host, id, record);
            let mut owner = match recorded()?.for_stop()? {
                Some(mut live) => {
                    live.stop(grace)
                        .map_err(crate::route::daemon::refusal::wire)?;
                    live
                }
                None => recorded()?.stopped(),
            };
            owner
                .delete()
                .map_err(crate::route::daemon::refusal::wire)?;
        }
        // A resumed attempt already deleted the environment record; its run tree
        // and private root are still removed by `close_run` below.
        let delete_environment =
            !validated.resume && !matches!(runtime, Runtime::Gone { stopped: false });
        if delete_environment {
            if let Some(mut owner) =
                crate::record::reopen::recorded(host, id, &validated.environment)?.stopped()
            {
                owner
                    .delete()
                    .map_err(crate::route::daemon::refusal::wire)?;
            }
        }
        // Also covers a runtime found gone without Delete and a partially deleted
        // private root. Ownership markers keep unrelated Sandboxes untouched.
        let expected_run = crate::record::sweep::recorded_run(
            &layerfs_home::disk::paths::run_root(&host.home),
            &validated.environment,
        );
        let owned = match crate::record::sweep::owned_run(
            &host.home,
            directory,
            &validated.environment,
        ) {
            Ok(owned) => owned,
            Err(why) => return Err(run_cleanup_refusal(vec![SdkValue::text(why)])),
        };
        let swept = crate::record::sweep::close_run(&host.home, directory, &validated.environment);
        let mut left = swept
            .failed
            .into_iter()
            .map(|(path, why)| {
                SdkValue::text(format!("runtime root {} was not removed: {why}", path.display()))
            })
            .collect::<Vec<_>>();
        // `close_run` intentionally keeps a mounted or non-empty private root
        // and reports some ownership failures only by skipping removal. Those
        // are not success for destroy: every owned run path and its private
        // root must be observably absent before Store or record cleanup.
        if left.is_empty() {
            let mut require_absent = |path: PathBuf| match std::fs::symlink_metadata(&path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Ok(_) => left.push(SdkValue::text(format!(
                    "runtime root {} still exists after cleanup",
                    path.display()
                ))),
                Err(error) => left.push(SdkValue::text(format!(
                    "runtime root {} could not be checked after cleanup: {error}",
                    path.display()
                ))),
            };
            if let Some(run) = owned {
                require_absent(run);
            }
            if let Some(run) = expected_run {
                require_absent(crate::record::sweep::private_root(&run));
            }
        }
        if !left.is_empty() {
            return Err(run_cleanup_refusal(left));
        }
        stage("destroy:AfterRunDeletion");

        let mut left = Vec::new();
        let mut ending = Vec::new();
        for (store, bound) in validated.bound {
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
        if runtime_stopped {
            refusal.detail = layerfs_home::disk::with_field(
                refusal.detail,
                crate::lifecycle::force_remove::RUNTIME_STOPPED,
                SdkValue::Bool(true),
            );
        }
        refusal
    })
}

/// The daemon-scoped arm of [`destroy`]. Validation and exact-process
/// admission precede mount clearing. Store rows and unmount receipts are ended
/// only after the daemon has stopped and its runtime folder has gone; command
/// and discovery records go last.
fn destroy_daemon(
    host: &Host,
    directory: &Path,
    store: &str,
    runtime: Runtime,
    extra: &[(String, Vec<Bound>)],
) -> Result<Destroyed, SdkRefusal> {
    let id = host.sandbox()?;
    // An unreadable older record names no process this build may stop. Keep
    // the established records-only behavior for that record and its intents.
    let value = crate::record::discovery::daemon_record(directory, store)
        .ok()
        .flatten();
    let recorded = value.and_then(|value| {
        let recorded = crate::record::reopen::recorded_daemon(host, id, &value).ok()?;
        Some((value, recorded))
    });
    let found = match recorded {
        None => None,
        Some((value, recorded)) => {
            let pid = value.pid();
            if matches!(runtime, Runtime::Gone { .. })
                && !crate::record::discovery::process_gone(&value)
            {
                return Err(refused(
                    "Busy",
                    format!(
                        "Sandbox {id}'s daemon of Store {store} was not proven gone; nothing was cleared, ended or deleted"
                    ),
                ));
            }
            match recorded.for_close() {
                Ok(live) => Some((value, live)),
                Err(refusal) => {
                    return Err(crate::lifecycle::serve::unreadable_daemon(
                        id, store, pid, &refusal,
                    ))
                }
            }
        }
    };
    let records = crate::record::discovery::workspaces(directory)?;
    let points: Vec<_> = records
        .iter()
        .filter(|(_, workspace)| workspace.store() == Some(store))
        .filter(|(_, workspace)| !crate::record::discovery::used_since(&records, workspace))
        .filter_map(|(_, workspace)| workspace.path().map(PathBuf::from))
        .collect();
    let workspaces = records
        .into_iter()
        .filter(|(_, workspace)| workspace.store() == Some(store))
        .collect::<Vec<_>>();
    for (json, _) in &workspaces {
        crate::record::unmount_guard::in_flight(&json.with_extension("unmount"))?;
    }
    let retired = if found.is_some() {
        crate::record::unmount_guard::retired_by(directory, store)?
    } else {
        Vec::new()
    };
    let mut bound = workspaces
        .iter()
        .filter_map(|(path, workspace)| {
            recorded_bound(workspace).map(|bound| Bound {
                path: workspace
                    .path()
                    .map(str::to_owned)
                    .unwrap_or_else(|| path.display().to_string()),
                bound: Some(bound),
            })
        })
        .collect::<Vec<_>>();

    // Terminate before clearing anything. In particular, incomparable boot
    // identity or a surviving process refuses Stop with every mount intact.
    stage("destroy:BeforeDaemonStop");
    let mut owner = if let Some((value, live)) = found {
        let owner = match live {
            Some(mut live) => {
                if let Runtime::Stop(grace) = runtime {
                    live.stop(grace)
                        .map_err(crate::route::daemon::refusal::wire)?;
                }
                live
            }
            None => crate::record::reopen::recorded_daemon(host, id, &value)?.stopped(),
        };
        Some(owner)
    } else {
        None
    };

    let process = cfg!(target_os = "macos") || crate::record::built_ins::is_host(id);
    let home = process.then(|| directory.join("workspaces"));
    stage("destroy:BeforeDaemonMountClear");
    crate::Daemon::clear_mounts(&points, home.as_deref()).map_err(|error| {
        refused(
            "Failed",
            format!("clearing the mounts of Sandbox {id}'s daemon of Store {store}: {error}"),
        )
    })?;
    if !process && !points.is_empty() {
        crate::lifecycle::serve::clear_inside(host, (id, directory), &points).map_err(|error| {
            refused(
                "Failed",
                format!(
                    "clearing the mounts of Sandbox {id}'s daemon of Store {store}: {}",
                    error.message
                ),
            )
        })?;
    }

    let mut ending = Vec::new();
    if let Some(owner) = &mut owner {
        owner
            .delete()
            .map_err(crate::route::daemon::refusal::wire)?;
        bound.extend(retired.iter().map(|receipt| receipt.intent.clone()));
        for (extra_store, bindings) in extra {
            if extra_store == store {
                bound.extend(bindings.iter().cloned());
            }
        }
        let handed = crate::lifecycle::mount_intents::end_reclaimed(host, store, &bound);
        if !handed.is_empty() {
            ending.push((store.to_owned(), handed));
        }
        for receipt in retired {
            receipt.collect()?;
        }
    }

    let runtime = crate::lifecycle::registry::environment(host).ok();
    for (path, workspace) in &workspaces {
        if let Some(wsid) = workspace.id() {
            crate::exec::settle::settle(directory, id, Some(wsid), true)?;
            crate::record::discovery::cleanup_commands(runtime.as_deref(), wsid)?;
        }
        let _sandbox = crate::record::lock_in(directory, id)?;
        crate::record::discovery::forget_records(path)?;
    }
    crate::lifecycle::registry::forget_daemon(directory, store)?;
    crate::record::discovery::forget_daemon(directory, store)?;
    Ok(Destroyed {
        left: Vec::new(),
        ending,
    })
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
fn stage(_point: &str) {}

/// Reaches a deterministic fault point only in the test-only build.
#[cfg(feature = "sandbox-fault")]
fn stage(point: &str) {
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
