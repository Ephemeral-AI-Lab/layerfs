//! The forced close of a Sandbox on a machine whose calls run in this
//! process (`native` on macOS and Linux), which bypasses Store and daemon
//! discovery and live unmount admission: only its runtime stops; the
//! machine, its Stores and saved history stay. A forced `machine.stop` of
//! a machine no provider holds stops each Sandbox's runtime the same way
//! ([`local_host`]).
use crate::lifecycle::mount_intents::{recorded_bound, Bound};
use crate::route::machine::{Deploy, Host, Message};
use layerfs_home::disk;
use layerfs_home::disk::paths;
use layerfs_home::reply::outcome::{refused, Outcome};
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
    let resume = if crate::record::discovery::started(directory)?.is_some() {
        false
    } else if crate::lifecycle::destroy::in_progress(directory)? {
        true
    } else {
        return Err(refused(
            "NoSuchSandbox",
            format!("no Sandbox {id} is recorded"),
        ));
    };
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
    // they answer `cancelled`, not the exit of the runtime's kill. A resumed
    // final deletion has already proven its runtime dead.
    if !resume {
        crate::exec::settle::settle(directory, &id, None, true)?;
    }
    let home_record = crate::record::SandboxRecord::read(&host.home, &id)?;
    let destroyed = if resume {
        crate::lifecycle::destroy::resume(host, directory, &[])?
    } else {
        crate::lifecycle::destroy::destroy(
            crate::lifecycle::destroy::Target::Sandbox { host, directory },
            crate::lifecycle::destroy::Runtime::Stop(0),
            &[],
        )?
    };
    let mut answer = vec![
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
        ("left", SdkValue::List(destroyed.left)),
    ];
    if let Some(ending) = crate::lifecycle::mount_intents::handed_destroyed(&destroyed.ending) {
        answer.push((crate::lifecycle::mount_intents::HANDED, ending));
    }
    let answer = SdkValue::Map(
        answer
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect(),
    );
    Ok(match home_record {
        Some(record) => crate::lifecycle::mount_intents::end_handed(&host.home, &record, answer),
        None => answer,
    })
}
