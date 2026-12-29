//! Whole-Sandbox destruction under the beside-folder discovery guard.
//!
//! Validation of every environment, daemon and Workspace record precedes every
//! effect. Once runtime death is established, the run folder and private root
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
use std::path::Path;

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
    destroy(host, directory, Runtime::Gone { stopped: true }, extra)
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
pub fn destroy(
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
        crate::record::sweep::close_run(&host.home, directory, &validated.environment);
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
