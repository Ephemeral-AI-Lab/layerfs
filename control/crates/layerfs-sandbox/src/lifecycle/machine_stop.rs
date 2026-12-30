//! The Sandbox side of a machine's start and stop (one root, one build,
//! 2026-12-09: Sandboxes are ephemeral). [`close_on`] closes every Sandbox
//! this home records on a machine, reached as the machine call says
//! ([`Reach`]), through [`crate::users::MACHINE`]'s `close_on`; it is never
//! refused because Sandboxes or Workspaces are there. [`force_stop`] is
//! `machine stop --force`: the provider crash stop of a machine whose
//! worker does not answer, then that close by the records alone.
//!
//! What a close skips, it reports and never deletes: a Sandbox folder whose
//! record cannot be read, a Sandbox a live process is creating or removing,
//! and the built-in host environment (never removed). Only the readable
//! records of the Sandboxes it closes go, with their run folders on the
//! side that ran them.
use crate::lifecycle::remove::{removed_held, RemoveRequest, Removed};
use crate::record::SandboxRecord;
use crate::route::machine::{Call, Host};
use layerfs_home::disk::paths;
use layerfs_home::lock::home as lock;
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::{failed, refused, Outcome};
use layerfs_machine::{Closed, Reach};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store::data::project::record::discovery::Guard;
use std::path::Path;
#[cfg(feature = "machine")]
use {
    crate::record::discovery,
    crate::users::MACHINE,
    layerfs_home::disk,
    layerfs_home::record::intent::Op,
    layerfs_machine::record::machine::MachineRecord,
    layerfs_machine::{
        force_record, machine_refusal as refusal, machine_spec, MachineUsers, Phases,
    },
};

type Result<T> = std::result::Result<T, SdkRefusal>;

/// Closes every Sandbox this home records on machine `machine`, reached as
/// `reach` says (see [`Reach`]); `events` carries the machine call's own
/// progress, so a close through the worker sends none of the forced
/// remove's phases there (they are not the machine call's). Each one closed
/// loses its home record (and, for [`Reach::Ended`], gets the home's
/// retired tombstone: its runtime ended with its worker); one that could
/// not be closed keeps it and is a sentence of `left`, as is each folder
/// skipped (see the module). For [`Reach::Lost`] (an unchanged
/// `machine.start`) only the Sandboxes the worker answers it no longer
/// holds are closed, as for `Ended`; nothing else is named, not even what
/// is skipped (the start that replaces the worker reports that). Fails
/// only when a record cannot be removed.
pub(crate) fn close_on(
    home: &Path,
    machine: &str,
    reach: Reach,
    _events: &mut Events<'_>,
) -> Result<Closed> {
    let mut closed = Closed::default();
    for name in paths::names(&home.join("sandbox")).map_err(failed)? {
        let record = match SandboxRecord::read(home, &name) {
            Ok(Some(record)) => record,
            Ok(None) => continue,
            Err(why) => {
                if reach != Reach::Lost {
                    closed.left.push(format!(
                        "Sandbox folder {name}: its record could not be read ({}), so it was kept",
                        why.message
                    ));
                }
                continue;
            }
        };
        if record.machine() != machine || crate::record::built_ins::is_host(&name) {
            continue;
        }
        let outcome = (|| {
            // Try only matching folders. Once held, check that another
            // operation did not replace the generation we saw above.
            let turn =
                crate::record::discovery::guard_soon(&record.dir(home), std::time::Duration::ZERO)?
                    .ok_or_else(|| refused("Busy", "another Sandbox operation is in progress"))?;
            let Some(current) = SandboxRecord::read(home, &name)? else {
                return Ok(None);
            };
            if current.machine() != machine || current.generation() != record.generation() {
                return Err(refused("Busy", "the Sandbox changed during machine close"));
            }
            if reach == Reach::Lost && !lost_on_worker(home, &current) {
                return Ok(None);
            }
            match reach {
                Reach::Worker => through_worker(home, &name, &turn),
                Reach::Ended | Reach::Lost => ended(home, &name),
                Reach::Native => native(home, &name, &turn),
            }
            .map(Some)
        })();
        match outcome {
            Ok(None) => continue,
            Err(_) if reach == Reach::Lost => continue,
            Ok(Some(left)) => {
                closed.closed.push(name);
                closed.left.extend(left);
            }
            Err(why) => closed.left.push(format!(
                "Sandbox {name} was not closed ({}: {}); its record stays",
                why.code, why.message
            )),
        }
    }
    Ok(closed)
}

/// Whether the machine's worker, which answers and is this build's, no
/// longer holds Sandbox `record` ([`Reach::Lost`]): one read of its
/// Workspace list, the read `sandbox.get` makes, answered `NoSuchSandbox`
/// (the worker's start closed it, as after a VM or Engine restart). Any
/// other answer, or none, says it may hold it still.
fn lost_on_worker(home: &Path, record: &SandboxRecord) -> bool {
    let mut quiet = |_| {};
    let mut events = Events::new(&mut quiet);
    let read = crate::route::machine::send::reach(
        home,
        &mut events,
        record,
        Call::ListWorkspaces { path: None },
        crate::route::machine::dispatch::unclosing,
    );
    matches!(read, Ok(Err(refusal)) if refusal.code == "NoSuchSandbox")
}

/// A machine call never runs a local close on a machine with a worker.
fn no_local(_host: Host, _call: Call) -> Outcome {
    Err(refused(
        "Unsupported",
        "a machine's close of its Sandboxes runs no local call",
    ))
}

fn no_local_held(
    host: Host,
    call: Call,
    _turn: &layerfs_store::data::project::record::discovery::Guard,
) -> Outcome {
    no_local(host, call)
}

/// Sandbox `name` closed through its machine's worker, forced, once: the
/// forced `sandbox.remove`, which stops its runtime, ends its Workspaces'
/// mount intents and removes its records on both sides.
fn through_worker(home: &Path, name: &str, turn: &Guard) -> Result<Vec<String>> {
    let request = RemoveRequest {
        name: name.to_owned(),
        force: true,
    };
    let mut quiet = |_| {};
    let mut events = Events::new(&mut quiet);
    Ok(
        match removed_held(home, &mut events, &request, no_local, no_local_held, turn)? {
            Removed::Stopped { left, .. } | Removed::AlreadyGone { left } => left,
        },
    )
}

/// Sandbox `name`, whose runtime ended with its machine's worker: its home
/// record goes, after the home's retired tombstone (best effort, its
/// failure a sentence) and the release of what this process holds for it.
/// Nothing is sent; the worker's own record and run folder go at its next
/// start. A run folder of it in this home's run root (a Sandbox whose
/// runtime ran in this process) goes with its private root
/// (`sweep::close_run`), so a create of the same name finds neither.
pub(crate) fn ended(home: &Path, name: &str) -> Result<Vec<String>> {
    let _home = lock::take(home)?;
    let _sandbox = crate::record::lock(home, name)?;
    let Some(record) = SandboxRecord::read(home, name)? else {
        return Ok(Vec::new());
    };
    let _ = crate::lifecycle::registry::forget(&record.dir(home));
    let dir = record.dir(home);
    // The provider proved this machine incarnation dead. Finish the same
    // binding-scoped Store cleanup from the caller's records before its home
    // folder goes; an already-clean worker reply makes this a no-op.
    let discarded = crate::lifecycle::mount_intents::discard_home(home, &record);
    let mut left: Vec<String> = crate::record::retire_reported(home, &record)
        .into_iter()
        .collect();
    left.extend(discarded.into_iter().filter_map(|item| match item {
        SdkValue::Text(text) => Some(text),
        _ => None,
    }));
    if let Some(daemon) = record.daemon() {
        crate::record::sweep::close_run(home, &dir, daemon);
    }
    crate::lifecycle::create::remove_folder(&dir)?;
    Ok(left)
}

/// Sandbox `name` on a machine whose calls run in this process: its
/// runtime stopped here, forced (`force_remove::close`), which removes its
/// record. Only an absent runtime can fall back to records-only cleanup.
/// A failed deletion must keep the evidence needed to retry.
fn native(home: &Path, name: &str, turn: &Guard) -> Result<Vec<String>> {
    let host = crate::lifecycle::force_remove::local_host(home, name)?;
    match crate::lifecycle::force_remove::close_held(
        &host,
        &[],
        &paths::sandbox_dir(home, name),
        turn,
    ) {
        Ok(value) => Ok(match value.get("left") {
            Some(SdkValue::List(items)) => (items.iter())
                .filter_map(|item| match item {
                    SdkValue::Text(text) => Some(text.clone()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        }),
        Err(why) if why.code == "NoSuchSandbox" => ended(home, name),
        Err(why) => Err(why),
    }
}

/// The Workspaces this home records in the Sandboxes on machine `name`,
/// `<sandbox>:<workspace>`: their uncommitted changes are not known once a
/// forced stop ended them (`<sandbox>:*` when none is recorded).
#[cfg(feature = "machine")]
fn unknown_workspaces(home: &Path, name: &str) -> Vec<String> {
    let mut unknown = Vec::new();
    for record in crate::record::sandboxes(home).unwrap_or_default() {
        if record.machine() != name || crate::record::built_ins::is_host(record.name()) {
            continue;
        }
        let found = discovery::workspaces(&record.dir(home)).unwrap_or_default();
        if found.is_empty() {
            unknown.push(format!("{}:*", record.name()));
        }
        for (path, workspace) in found {
            let fallback = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("unknown")
                .to_owned();
            let value =
                (workspace.name().or_else(|| workspace.path())).map_or(fallback, str::to_owned);
            unknown.push(format!("{}:{value}", record.name()));
        }
    }
    unknown
}

/// `machine stop --force` of machine `name`, its machine lock held: the
/// provider crash stop (none on a machine no provider holds), then every
/// Sandbox on it closed without asking its worker ([`Reach::Ended`], or
/// [`Reach::Native`] where its runtimes run in this process).
#[cfg(feature = "machine")]
pub(crate) fn force_stop(home: &Path, name: &str, mut phases: Phases<'_, '_>) -> Outcome {
    let intent = Op::begin(
        "machine.stop",
        "check",
        SdkValue::map([("force", SdkValue::Bool(true))]),
    )?;
    let spec = {
        let _home = lock::take(home)?;
        let machine = force_record(home, name)?;
        let spec = machine_spec(home, &machine)
            .map_err(|r| MACHINE.related().nameless_fix(home, name, r))?;
        update(home, name, |record| record.with_op(&intent))?;
        spec
    };
    if let Err(stopped) = phases.checkpoint("check", name) {
        let _home = lock::take(home)?;
        update(home, name, |record| {
            record.with_last_op(&intent, "stopped", disk::now_ms())
        })?;
        return Err(stopped);
    }
    let intent = intent.at("stop");
    {
        let _home = lock::take(home)?;
        update(home, name, |record| record.with_op(&intent))?;
    }
    phases.begin("stop");
    let provided = spec.kind.provided();
    let unknown = unknown_workspaces(home, name);
    if provided {
        let outcome = phases.run_alive("stop", || layerfs_machine::platform::stop_force(&spec));
        if let Err(error) = outcome.and_then(|stopped| stopped.map_err(refusal)) {
            // what the provider did is not known unless it refused up front
            let uncertain = error.code != "Unsupported";
            let _home = lock::take(home)?;
            update(home, name, |record| match uncertain {
                true => record.with_op(&intent.clone().as_uncertain().unowned()),
                false => record.without_op(),
            })?;
            return Err(error);
        }
    }
    let reach = match provided {
        true => Reach::Ended,
        false => Reach::Native,
    };
    let closed = close_on(home, name, reach, phases.events())?;
    {
        let _home = lock::take(home)?;
        match std::fs::remove_file(paths::worker_record(home, name)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(failed(error)),
        }
        // a worker that was outdated or did not answer is gone with it
        update(home, name, |record| {
            (record.without_op().with("state", SdkValue::text("stopped"))).mended()
        })?;
    }
    // no probe: it could contact the worker just stopped
    phases.end();
    let done = layerfs_machine::done(name, Some("stopped"));
    let done = layerfs_machine::with_closed(done, &closed);
    Ok(layerfs_machine::with_stopped(done, true, &unknown))
}

#[cfg(feature = "machine")]
fn update(
    home: &Path,
    name: &str,
    change: impl FnOnce(MachineRecord) -> MachineRecord,
) -> Result<()> {
    change(MachineRecord::of(home, name)?).write(home)
}
