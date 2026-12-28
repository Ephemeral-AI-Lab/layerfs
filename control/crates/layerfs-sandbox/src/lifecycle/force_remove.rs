//! The forced close of a Sandbox on a machine whose calls run in this
//! process (`native` on macOS and Linux), which bypasses Store and daemon
//! discovery and live unmount admission: only its runtime stops; the
//! machine, its Stores and saved history stay. A forced `machine.stop` of
//! a machine no provider holds stops each Sandbox's runtime the same way
//! ([`local_host`], `Recorded::stop_now`).
use crate::lifecycle::mount_intents::{recorded_bound, Bound};
use crate::route::machine::{Deploy, Host, Message};
use layerfs_home::disk;
use layerfs_home::disk::paths;
use layerfs_home::reply::outcome::{failed, refused, Outcome};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;

/// The host operation's view, in this process, of Sandbox `sandbox` on a
/// machine whose calls run here, from its own records alone: no Store,
/// project or daemon is resolved.
pub fn local_host(home: &Path, sandbox: &str) -> Result<Host, SdkRefusal> {
    let id = disk::opened(home)?.id;
    Ok(Host {
        home: home.to_path_buf(),
        store: String::new(),
        project: String::new(),
        sandbox: Some(sandbox.to_owned()),
        store_record: None,
        store_path: None,
        deploy: Some(Deploy {
            local_dir: Some(paths::run_root(home).display().to_string()),
            container_prefix: Some(layerfs_home::names::provider_prefix(&id)),
            ..Deploy::default()
        }),
        postgresql: None,
        message: Message::Absent,
        reach_hint: None,
        others: Vec::new(),
    })
}

/// The refusal detail field a forced close sets once its runtime stopped.
pub const RUNTIME_STOPPED: &str = "runtime_stopped";

/// Refuses while a live process holds machine `machine` (a forced
/// `machine.stop` in progress, for one). An unresolved intent does not stop
/// a forced close, whether an ended process left it or this process did.
pub fn machine_free(home: &Path, machine: &str) -> Result<(), SdkRefusal> {
    let Some(machine) = layerfs_machine::record::machine::MachineRecord::read(home, machine)?
    else {
        return Ok(());
    };
    match machine.op() {
        Some(op) if op.mine() && op.uncertain() => Ok(()),
        _ => machine.not_running(),
    }
}

/// Forced `sandbox.remove` of the Sandbox `host` names, on this process's
/// kernel: no daemon control call, Store open, active-Workspace refusal or
/// retry. Its running commands are cancelled first, as every forced close
/// does (`crate::exec::settle::settle`). The backend's Stop checks the runtime identity and ends its
/// mounts and processes; its Delete independently checks the physical
/// detach before the runtime goes. Answers each recorded or `held`
/// Workspace as `unknown`: its uncommitted changes end with the Sandbox.
/// Once the runtime is stopped, each Workspace's mount intent is ended
/// once (`crate::lifecycle::mount_intents`); one it could not end is in `left`.
/// A record this build does not read never reaches it: `sandbox.remove`
/// forgets it first (`crate::record::reopen::unread`).
pub fn close(host: &Host, held: &[String]) -> Outcome {
    let directory = crate::record::discovery::sandbox_dir(host)?;
    let turn = crate::record::discovery::guard(&directory)?;
    close_held(host, held, &directory, &turn)
}

/// [`close`] under its caller's Sandbox discovery turn.
pub(crate) fn close_held(
    host: &Host,
    held: &[String],
    directory: &Path,
    _turn: &layerfs_store::data::project::record::discovery::Guard,
) -> Outcome {
    let id = host.sandbox()?.to_owned();
    let value = crate::record::discovery::started(directory)?
        .ok_or_else(|| refused("NoSuchSandbox", format!("no Sandbox {id} is recorded")))?;
    let mut bound = crate::record::discovery::workspaces(directory)?
        .into_iter()
        .map(|(path, record)| {
            let store = record.store().unwrap_or_default().to_owned();
            let bound = Bound {
                path: (record.path().map(str::to_owned))
                    .unwrap_or_else(|| path.display().to_string()),
                bound: recorded_bound(&record),
            };
            (store, bound)
        })
        .collect::<Vec<_>>();
    for path in held {
        if !bound.iter().any(|(_, known)| &known.path == path) {
            let path = path.to_owned();
            bound.push((String::new(), Bound { path, bound: None }));
        }
    }
    // its running commands are each marked and cancelled first (D-10), so
    // they answer `cancelled`, not the exit of the runtime's kill
    crate::exec::settle::settle(directory, &id, None, true)?;
    crate::record::reopen::recorded(host, &id, &value)?.stop_now()?;
    // The runtime is confirmed stopped from here on: a later failure says so,
    // so the record shows it stopped instead of as it was.
    let after_stop = |mut refusal: SdkRefusal| {
        refusal.detail = disk::with_field(refusal.detail, RUNTIME_STOPPED, SdkValue::Bool(true));
        refusal
    };
    // The daemon Stores are listed once here (#1732) and the same set drives
    // both the stop/delete loop below and the mount-intent ending after it,
    // so a forced remove acts on one consistent set and never re-lists the
    // folder after it has begun removing records.
    let stores = crate::record::discovery::daemon_stores(directory).map_err(after_stop)?;
    // each daemon, then the environment, each stopped and deleted once
    for store in &stores {
        let Some(daemon) =
            crate::record::discovery::daemon_record(directory, store).map_err(after_stop)?
        else {
            continue;
        };
        let recorded = || crate::record::reopen::recorded_daemon(host, &id, &daemon);
        let mut owner = match recorded().and_then(|r| r.for_stop()).map_err(after_stop)? {
            Some(mut live) => {
                live.stop(0)
                    .map_err(|error| after_stop(crate::route::daemon::refusal::wire(error)))?;
                live
            }
            None => recorded().map_err(after_stop)?.stopped(),
        };
        owner
            .delete()
            .map_err(|error| after_stop(crate::route::daemon::refusal::wire(error)))?;
    }
    let stopped = crate::record::reopen::recorded(host, &id, &value)
        .map_err(after_stop)?
        .stopped();
    if let Some(mut runtime) = stopped {
        runtime
            .delete()
            .map_err(|error| after_stop(crate::route::daemon::refusal::wire(error)))?;
    }
    // their owner is stopped: each Workspace's mount intent is ended once,
    // on its own Store
    let record = crate::record::SandboxRecord::read(&host.home, &id).map_err(after_stop)?;
    // the runtime is confirmed stopped: write the durable home tombstone
    // before the record (the folder) goes, best effort as a close does
    // (`crate::lifecycle::not_retired`): a failed write is reported in `left`
    let unretired = (record.as_ref())
        .and_then(|record| crate::record::retire(&host.home, record).err())
        .map(|refusal| crate::lifecycle::serve::not_retired(&id, &refusal.message));
    let mut left = Vec::new();
    for store in stores
        .into_iter()
        .chain(bound.iter().map(|(store, _)| store.clone()))
        .collect::<std::collections::BTreeSet<_>>()
    {
        let of_store = (bound.iter())
            .filter(|(owner, _)| *owner == store)
            .map(|(_, bound)| bound.clone())
            .collect::<Vec<_>>();
        if of_store.is_empty() {
            continue;
        }
        let open = crate::lifecycle::mount_intents::store_of(&host.home, &store);
        left.extend(crate::lifecycle::mount_intents::end(
            open.as_ref().map_err(String::as_str),
            &of_store,
        ));
    }
    left.extend(unretired);
    // the tables are whole after a holder's panic (layerfs-project#177)
    crate::lifecycle::registry::SANDBOXES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .retain(|(folder, _), _| *folder != directory);
    crate::lifecycle::registry::ENVIRONMENTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(directory);
    crate::lifecycle::create::unmounted(directory).map_err(after_stop)?;
    std::fs::remove_dir_all(directory).map_err(|error| after_stop(failed(error)))?;
    layerfs_home::record::generation::moved_above(directory);
    Ok(SdkValue::map([
        ("kind", SdkValue::text("Closed")),
        ("sandbox", SdkValue::text(id)),
        (
            "unknown",
            SdkValue::List(
                (bound.into_iter())
                    .map(|(_, b)| SdkValue::Text(b.path))
                    .collect(),
            ),
        ),
        ("left", SdkValue::List(left)),
    ]))
}
