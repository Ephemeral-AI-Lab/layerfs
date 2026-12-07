//! `sandbox.remove` (call surface 2.0; `sandbox.close` before it), and the
//! removal of a Sandbox whose create never recorded an id: one whose create
//! may have started a daemon (its record names one on `native`; its
//! machine's worker may keep one elsewhere) is closed as a started one is,
//! so its daemon is stopped, or the remove is refused and the record kept.
//!
//! A remove records its `op` intent (`sandbox.remove`, #536 §7.1) under the
//! home and Sandbox locks before it stops the runtime, and removes the
//! record at the end. A live intent of another operation refuses it
//! `Busy`; a gone owner's uncertain intent does not: `sandbox.remove` is the
//! call that clears it. Its progress is its op's phases: `cancel` (forced,
//! one event per command this home records), `stop` and `delete`.
//!
//! The home's retired tombstone of the Sandbox is written before its record
//! goes only when its runtime is confirmed stopped (a close answered
//! `Closed`), confirmed gone (its side answered `NoSuchSandbox` with
//! `containerGone`, or its machine is recorded stopped) or never started (a
//! create that ended claiming the name). A removal that leaves a runtime it
//! did not stop (a record this build does not read or reopen, a worker that
//! keeps its record, a machine whose record has no 2.0 name or whose VM a
//! live read found missing, which may come back) writes none: no evidence
//! is the safe outcome, a tombstone would prove a live mount dead.
use super::super::family::named;
use super::super::record::{self, SandboxRecord};
use super::super::route::direct;
use super::super::status::list::handle;
use super::create::remove_folder;
use crate::route::machine::send::{on_machine, Local};
use crate::route::machine::Call;
use layerfs_home::disk;
use layerfs_home::lock::entity::EntityLock;
use layerfs_home::record::intent::Op;
use layerfs_home::record::settle::{self as core, Decision, Hold, Reach};
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::{refused, shell_word, with_fix, with_next};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;
use std::sync::atomic::AtomicBool;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// The op's name a remove records.
pub const OP: &str = "sandbox.remove";

/// `sandbox.remove(sandbox, { force })`.
#[derive(Clone, Debug, Default)]
pub struct RemoveRequest {
    /// The Sandbox's name.
    pub name: String,
    /// Remove it even while Workspaces are mounted or commands run.
    pub force: bool,
}

/// How a remove ended.
pub enum Removed {
    /// Its runtime stopped and its record went: the Workspaces it ended
    /// (their handles), whose uncommitted changes ended with it.
    Stopped {
        /// The handles of the Workspaces the stop ended.
        unmounted: Vec<String>,
        /// Each sentence about what may be left: a Workspace whose mount
        /// intent could not be ended in its Store.
        left: Vec<String>,
    },
    /// Its runtime was gone already, it never recorded one, or it was
    /// recorded under the retired docker backend; its record went.
    AlreadyGone {
        /// Each sentence about what may be left unrecorded.
        left: Vec<String>,
    },
}

/// The phases a remove reports, in order.
const PHASES: [&str; 3] = ["cancel", "stop", "delete"];

/// Sends progress event `phase` of the remove: `done` and `total` count
/// the phases, or for `cancel` the commands.
fn phase(events: &mut Events<'_>, phase: &str, counted: Option<(usize, usize)>) {
    let count = |n: usize| i64::try_from(n).ok();
    let (done, total) = counted.unwrap_or_else(|| {
        let at = PHASES.iter().position(|name| *name == phase).unwrap_or(0);
        (at, PHASES.len())
    });
    events.phase(phase, count(done), count(total), Vec::new());
}

/// The last phase ended: all are done.
fn done(events: &mut Events<'_>) {
    phase(events, "delete", Some((PHASES.len(), PHASES.len())));
}

/// The texts of list `items`.
fn texts(items: &[SdkValue]) -> impl Iterator<Item = &str> {
    items.iter().filter_map(|item| match item {
        SdkValue::Text(text) => Some(text.as_str()),
        _ => None,
    })
}

/// Stops the Sandbox and removes its record. A remove without `force`
/// refused because the Sandbox's Store is of an older schema version (the
/// Store call's `OldStore`, or a daemon that did not open it and said so)
/// answers `OldStore` with the version and the forced remove as its fix,
/// which goes by the Sandbox's records and runtime, not its Store.
/// `local` runs the close on a machine whose calls run in this process: the
/// control-layer workspace crate's `route::dispatch::call`, which drains the
/// Sandbox's Workspaces (this crate sits below it).
pub fn remove(
    home: &Path,
    events: &mut Events<'_>,
    request: &RemoveRequest,
    local: Local,
) -> Result<Removed> {
    removed(home, events, request, local).map_err(|refusal| {
        // an unknown outcome stays as it is: its record keeps the intent
        let status = match request.force || refusal.code == "Unknown" {
            true => None,
            false => layerfs_store::admin::status::state::outdated_status(&refusal),
        };
        let Some(status) = status else {
            return refusal;
        };
        let fix = format!(
            "layerfs sandbox remove {} --force",
            shell_word(&request.name)
        );
        with_fix(
            refused(layerfs_store::admin::status::state::OLD_STORE, status),
            fix,
        )
    })
}

pub fn settle_dead(home: &Path, name: &str) -> Result<Option<SandboxRecord>> {
    settle_dead_matching(home, name, |op_name| op_name == OP)
}

pub fn settle_dead_any(home: &Path, name: &str) -> Result<Option<SandboxRecord>> {
    settle_dead_matching(home, name, |op_name| {
        matches!(op_name, OP | "sandbox.create")
    })
}

/// Sandbox `name` as the settle core's entity, for the operations
/// `matches_op` names: a dead one is `last_op` `stopped` from the record
/// alone, written under the home's and the Sandbox's locks.
struct Sandbox<'a> {
    home: &'a Path,
    name: &'a str,
    matches_op: fn(&str) -> bool,
}

impl core::Entity for Sandbox<'_> {
    type Record = SandboxRecord;
    type Change = ();

    fn home(&self) -> &Path {
        self.home
    }

    fn read(&self) -> Result<Option<SandboxRecord>> {
        SandboxRecord::read(self.home, self.name)
    }

    fn op(&self, record: &SandboxRecord) -> Option<Op> {
        record.op().filter(|op| (self.matches_op)(op.name()))
    }

    /// [`Self::decide`] reads nothing but the `op`, so only a change to the
    /// `op` makes the decision stale; a change beside it (another mount's
    /// daemon entry, say) is kept, since the write goes over the record as
    /// it is then (layerfs-project#373 N16).
    fn same(&self, decided: &SandboxRecord, now: &SandboxRecord) -> bool {
        decided.op() == now.op()
    }

    fn hold(&self, _op: &Op) -> Hold {
        Hold::HomeThenEntity
    }

    fn lock(&self, _stop: Option<&AtomicBool>) -> Result<EntityLock> {
        record::lock(self.home, self.name)
    }

    fn decide(&self, _record: &SandboxRecord, _op: &Op, _reach: Reach) -> Result<Decision<()>> {
        Ok(Decision::Before(()))
    }

    fn apply(&self, now: SandboxRecord, op: &Op, _change: ()) -> Result<SandboxRecord> {
        let settled = now.with_last_op(op, "stopped", disk::now_ms());
        settled.write(self.home)?;
        Ok(settled)
    }
}

fn settle_dead_matching(
    home: &Path,
    name: &str,
    matches_op: fn(&str) -> bool,
) -> Result<Option<SandboxRecord>> {
    layerfs_home::names::SandboxName::parse(name)?;
    let sandbox = Sandbox {
        home,
        name,
        matches_op,
    };
    core::settle(&sandbox, Reach::Records, None)
}

/// [`remove`], as it is attempted once.
fn removed(
    home: &Path,
    events: &mut Events<'_>,
    request: &RemoveRequest,
    local: Local,
) -> Result<Removed> {
    let home = home.to_path_buf();
    let name = request.name.as_str();
    let _ = settle_dead(&home, name)?;
    let found = named(&home, name)?;
    #[cfg(feature = "machine")]
    let found = if found.machine_stop_unknown() {
        crate::lifecycle::machine_stop::settle_unknown(&home, found.machine())?;
        named(&home, name)?
    } else {
        found
    };
    // the built-in host environment is never removed; a first use that
    // never recorded its environment leaves a record `remove` may forget
    if crate::record::built_ins::is_host(name) && found.environment().is_some() {
        return Err(refused(
            "InvalidInput",
            "host is the built-in host environment and is never removed: unmount its Workspaces \
             (`layerfs workspace list --sandbox host`), and its daemons end by themselves once idle",
        ));
    }
    if let Some(container) = found.retired_container() {
        let container = format!(
            "its container of the retired docker backend was not touched: {}",
            super::super::record::reopen::container_fix(container.as_deref())
        );
        return forget(&home, events, name, container, Worker::Ask, local);
    }
    // a Sandbox on a machine whose record has no 2.0 name (RV3 FAIL 1), or
    // whose VM a live read found missing: nothing on that machine is
    // reached, its worker included, and neither proves its runtime gone
    let machine = found.machine();
    let on = layerfs_machine::record::machine::MachineRecord::read(&home, machine)?;
    if let Some(on) = on.filter(|record| record.gone()) {
        let first = match on.nameless() {
            true => format!(
                "machine {machine}'s record has no 2.0 name, so nothing on it was touched: the \
                 Sandbox's daemon and run folder there, if any, stay in the VM or container an \
                 earlier build made, which no call reaches"
            ),
            false => missing_vm(machine, None),
        };
        return forget(&home, events, name, first, Worker::Skip, local);
    }
    // a record of an earlier layout (3: one project, one daemon) is never
    // migrated: its records go, and its worker forgets its own (D8)
    if found.outdated() && !found.retired() {
        let first = "its record is of an earlier build (one project, one daemon), so only its \
                     records were removed and no signal was sent: its daemon, if it still runs, \
                     was not stopped"
            .to_owned();
        return forget(&home, events, name, first, Worker::Ask, local);
    }
    if let Some(unnamed) = foreign(&home, &found)? {
        return forget(&home, events, name, unnamed, Worker::Ask, local);
    }
    // a local record this build does not read (RV3 FAIL 2, 3): its
    // identity cannot be checked, so nothing is signalled and no Store or
    // daemon is resolved. A forwarded record is not local (records layout
    // 4: a daemon entry names the forward): it goes on to its worker below
    if let Some(daemon) = found.daemon().filter(|_| !direct::forwarded(&found)) {
        if let Some(why) = crate::record::reopen::unread(daemon) {
            let first = crate::lifecycle::serve::unread_left(daemon, &why);
            return forget(&home, events, name, first, Worker::Ask, local);
        }
    }
    // a machine recorded stopped runs no daemon and its worker is not
    // reached: a Sandbox whose runtime a forced `machine.stop` ended, or any
    // with `force`, goes by its records alone; without either, the remove
    // says how it can go
    if let Some(first) = stopped_on(&home, &found, request.force)? {
        return forget(&home, events, name, first, Worker::Gone, local);
    }
    let force = request.force;
    // the commands this home records, which a forced remove cancels first
    let running = match force {
        true => crate::record::exec::running(&named(&home, name)?.dir(&home)).unwrap_or_default(),
        false => Vec::new(),
    };
    let first = if running.is_empty() { "stop" } else { "cancel" };
    let op = Op::begin(OP, first, SdkValue::map([("force", SdkValue::Bool(force))]))?;
    // an unstarted Sandbox whose create may have started a daemon is closed
    // like a started one; its create's intent comes back if the close fails
    let (record, created) = {
        let _lock = layerfs_home::lock::home::take(&home)?;
        let _sandbox = record::lock(&home, name)?;
        let Some(record) = SandboxRecord::read(&home, name)? else {
            return Err(refused("NoSuchSandbox", format!("no Sandbox named {name}")));
        };
        clearable(&record)?;
        if record.id().is_none() && !may_run(&home, &record) {
            return remove_unstarted(&home, &record);
        }
        let created = record.id().is_none().then(|| record.op()).flatten();
        let record = record.with_op(&op);
        record.write(&home)?;
        (record, created)
    };
    for (done, _) in running.iter().enumerate() {
        phase(events, "cancel", Some((done, running.len())));
    }
    // the Workspaces this home records, by kernel path, for their handles
    let known: Vec<(String, String)> = (crate::record::discovery::workspaces(&record.dir(&home))?)
        .into_iter()
        .filter_map(|(_, workspace)| {
            let path = workspace.path()?.to_owned();
            Some((path, handle(name, &workspace)?))
        })
        .collect();
    let handle_of = |path: &str| match known.iter().find(|(at, _)| at == path) {
        Some((_, handle)) => handle.clone(),
        None => format!("{name}:{path}"),
    };
    let mut held = None;
    // a Sandbox reached directly keeps its Workspace records here: its
    // worker is told which it holds (#535 G4), and its commands' records
    // are settled here (D-10: `Busy`, or cancelled first with `force`)
    if direct::forwarded(&record) {
        let settled = crate::exec::remote::settle(events, (&home, &record), None, force)
            .and_then(|()| direct::held(&home, &record));
        match settled {
            Ok(paths) => held = Some(paths),
            Err(refusal) => {
                let _lock = layerfs_home::lock::home::take(&home)?;
                let _sandbox = record::lock(&home, name)?;
                if let Some(now) = SandboxRecord::read(&home, name)? {
                    match &created {
                        Some(created) => now.with_op(created),
                        None => now.without_op(),
                    }
                    .write(&home)?;
                }
                return Err(shown(refusal, &handle_of));
            }
        }
    }
    if first == "cancel" {
        if events.stopped() {
            return stopped_before_stop(&home, name, record.machine(), &op.at("cancel"));
        }
        let _sandbox = record::lock(&home, name)?;
        if let Some(now) = SandboxRecord::read(&home, name)? {
            now.with_op(&op.clone().at("stop")).write(&home)?;
        }
    }
    phase(events, "stop", None);
    if events.stopped() {
        return stopped_before_stop(&home, name, record.machine(), &op.clone().at("stop"));
    }
    let stopped = if force && layerfs_machine::runs_here(&home, record.machine()).unwrap_or(false) {
        // a forced remove on a machine whose calls run in this process needs
        // no Store or daemon discovery, even when active mounts or a broken
        // Store would block the ordinary route
        let machine_name = record.machine().to_owned();
        let home_dir = home.clone();
        let sandbox_name = name.to_owned();
        let held_paths = held.clone();
        events
            .run_alive("stop", move || {
                crate::lifecycle::force_remove::machine_free(&home_dir, &machine_name)
                    .and_then(|()| {
                        crate::lifecycle::force_remove::local_host(&home_dir, &sandbox_name)
                    })
                    .and_then(|host| {
                        crate::lifecycle::force_remove::close(
                            &host,
                            held_paths.as_deref().unwrap_or(&[]),
                        )
                    })
            })
            .unwrap_or_else(Err)
    } else {
        on_machine(&home, events, &record, Call::Close { force, held }, local)
    };
    let _lock = layerfs_home::lock::home::take(&home)?;
    // on `native` the Sandbox's own side removed the folder already
    let dir = record.dir(&home);
    let _sandbox = match dir.exists() {
        true => Some(record::lock(&home, name)?),
        false => None,
    };
    match stopped {
        // a record its side does not read went by its records alone, no
        // signal sent (RV3 FAIL 2, 3): as gone, `left` saying what may
        // remain. Its daemon may still run, so no tombstone is written
        Ok(value) if value.get_text("kind") == Some("Forgotten") && value.get("left").is_some() => {
            phase(events, "delete", None);
            direct::release(&home, &record);
            remove_folder(&dir)?;
            done(events);
            let left = match value.get("left") {
                Some(SdkValue::List(items)) => texts(items).map(str::to_owned).collect(),
                _ => Vec::new(),
            };
            Ok(Removed::AlreadyGone { left })
        }
        Ok(value) => {
            phase(events, "delete", None);
            direct::release(&home, &record);
            // only a close that stopped the runtime proves its mounts dead;
            // a retired docker record its side forgot left its container
            let unretired = match value.get_text("kind") {
                Some("Closed") => retire_home(&home, &record, &dir),
                _ => None,
            };
            remove_folder(&dir)?;
            let unmounted = match value.get("unknown") {
                Some(SdkValue::List(paths)) => texts(paths).map(&handle_of).collect(),
                _ => Vec::new(),
            };
            // a mount intent its stop could not end says what ends it
            // where this Sandbox ran
            let left = match value.get("left") {
                Some(SdkValue::List(items)) if !items.is_empty() => {
                    let store = record.stores().into_iter().next().unwrap_or_default();
                    let remedy = crate::lifecycle::mount_intents::remedy(&home, &record, &store);
                    texts(items)
                        .map(|said| format!("{said}; {remedy}"))
                        .collect()
                }
                _ => Vec::new(),
            };
            let left = left.into_iter().chain(unretired).collect();
            done(events);
            Ok(Removed::Stopped { unmounted, left })
        }
        // a Sandbox already gone loses its record too; its side's reclaim
        // names a tombstone it could not write in its `left` detail. Only a
        // daemon its side found gone or stopped (`containerGone`) proves its
        // mounts dead: any other `NoSuchSandbox` (no started record, no
        // daemon keys) inspected no runtime, so no tombstone is written
        Err(refusal) if refusal.code == "NoSuchSandbox" => {
            phase(events, "delete", None);
            direct::release(&home, &record);
            let reclaimed: Vec<String> = match refusal.detail.get("left") {
                Some(SdkValue::List(items)) => texts(items).map(str::to_owned).collect(),
                _ => Vec::new(),
            };
            let unretired = match refusal.detail.get_bool("containerGone") {
                true => retire_home(&home, &record, &dir),
                false => None,
            };
            let left = reclaimed.into_iter().chain(unretired).collect();
            remove_folder(&dir)?;
            done(events);
            Ok(Removed::AlreadyGone { left })
        }
        // its outcome is not known: the intent stays unowned and uncertain, so
        // it never blocks as `Unresolved` and settles on the next write
        Err(refusal) if refusal.code == "Unknown" => {
            let op = op.at("stop").as_uncertain().unowned();
            if let Some(now) = SandboxRecord::read(&home, name)? {
                now.with_op(&op).write(&home)?;
            }
            op.log_uncertain(&home, "sandbox", name, &refusal.message);
            Err(shown(refusal, &handle_of))
        }
        // a certain failure leaves the Sandbox as it was, its create's
        // intent included, except a forced remove whose runtime already
        // stopped: the record says so
        Err(refusal) => {
            if let Some(now) = SandboxRecord::read(&home, name)? {
                let stopped = refusal
                    .detail
                    .get_bool(crate::lifecycle::force_remove::RUNTIME_STOPPED);
                match (stopped, &created) {
                    (true, _) => now.without_op().with_machine_stop(true),
                    (false, Some(created)) => now.with_op(created),
                    (false, None) => now.without_op(),
                }
                .write(&home)?;
            }
            Err(shown(refusal, &handle_of))
        }
    }
}

/// A remove's refusal with the fields the caller's next call needs: a
/// `Busy` or `Unknown` names the commands `running` (their exec ids), an
/// `InUse` (`MountsActive`) the Workspaces mounted, by handle.
fn shown(refusal: SdkRefusal, handle_of: &dyn Fn(&str) -> String) -> SdkRefusal {
    let listed = |field: &str| match refusal.detail.get(field) {
        Some(SdkValue::List(items)) => Some(items.clone()),
        _ => None,
    };
    match refusal.code.as_str() {
        "Busy" | "Unknown" => match listed("execs") {
            Some(execs) => with_next(refusal, "running", SdkValue::List(execs)),
            None => refusal,
        },
        "MountsActive" => match listed("workspaces") {
            Some(paths) => {
                let handles = texts(&paths).map(handle_of).map(SdkValue::Text).collect();
                with_next(refusal, "workspaces", SdkValue::List(handles))
            }
            None => refusal,
        },
        _ => refusal,
    }
}

/// What Sandbox `record` left when its daemon's recorded name is not the
/// one this home gives it (`<prefix><name>`, the run folder an earlier
/// build named `lfs-<home id8>-<name>`): its run folder and daemon process,
/// which this build neither reopens nor deletes, and the line that removes
/// them. The process is named only while the one its record identifies
/// (id, start time and boot) still runs (RV3 FAIL 4): a reused id is never
/// offered to `kill`. `None` for a record with the name this home gives,
/// or none.
fn foreign(home: &Path, record: &SandboxRecord) -> Result<Option<String>> {
    let Some(daemon) = record.daemon() else {
        return Ok(None);
    };
    let Some(recorded) = daemon.name() else {
        return Ok(None);
    };
    let id = disk::opened(home)?.id;
    let given = format!(
        "{}{}",
        layerfs_home::names::provider_prefix(&id),
        record.name()
    );
    let legacy = format!(
        "{}{}",
        layerfs_home::names::legacy_prefix(&id),
        record.name()
    );
    if recorded == given || recorded == legacy {
        return Ok(None);
    }
    let folder = daemon.directory().unwrap_or(recorded);
    let word = shell_word(folder);
    let said = format!(
        "its record names {recorded}, which this build does not give it, so its run folder \
         {folder} and its daemon process were not touched"
    );
    let process = crate::record::reopen::recorded_process(daemon);
    Ok(Some(match process {
        Ok(process) if process.alive() => {
            let pid = process.pid;
            format!(
                "{said}: process {pid} still runs, and `kill {pid}; rm -rf {word}` removes them"
            )
        }
        Ok(_) => format!(
            "{said}: the process its record names is gone, and `rm -rf {word}` removes the folder"
        ),
        Err(_) => format!(
            "{said}: its record does not identify that process, so none is named here, and \
             `rm -rf {word}` removes the folder once nothing runs in it"
        ),
    }))
}

/// Removes the record of Sandbox `name` that this build does not reopen:
/// one recorded under the retired docker backend (D-8,
/// layerfs-project#111), one whose daemon's name this home does not give
/// ([`foreign`]), one on a machine whose record has no 2.0 name or whose VM
/// a live read found missing, or one on a machine recorded stopped. Its
/// machine's worker is asked once to drop its own record of it (a worker
/// that cannot be reached or refuses leaves that record, and `left` says
/// so), unless `worker` skips it, then the home's record goes. Nothing it
/// ran is touched; `first`, the first of `left`, says what was left. The
/// home's retired tombstone is written only for [`Worker::Gone`], whose
/// runtime is confirmed gone: a worker that keeps its record, or one that
/// forgot it without stopping it, proves nothing.
fn forget(
    home: &Path,
    events: &mut Events<'_>,
    name: &str,
    first: String,
    worker: Worker,
    local: Local,
) -> Result<Removed> {
    let record = {
        let _lock = layerfs_home::lock::home::take(home)?;
        let _sandbox = record::lock(home, name)?;
        let Some(record) = SandboxRecord::read(home, name)? else {
            return Err(refused("NoSuchSandbox", format!("no Sandbox named {name}")));
        };
        clearable(&record)?;
        record
    };
    let here = layerfs_machine::runs_here(home, record.machine()).unwrap_or(false);
    let left = match (here, worker) {
        // the record of a Sandbox on a machine whose calls run in this
        // process is the folder removed below
        (true, _) | (_, Worker::Skip | Worker::Gone) => None,
        _ => on_machine(
            home,
            events,
            &record,
            Call::Close {
                force: true,
                held: None,
            },
            local,
        )
        .err()
        .filter(|refusal| refusal.code != "NoSuchSandbox")
        .map(|refusal| refusal.message),
    };
    phase(events, "delete", None);
    let _lock = layerfs_home::lock::home::take(home)?;
    let dir = record.dir(home);
    {
        let _sandbox = record::lock(home, name)?;
        direct::release(home, &record);
    }
    let unretired = match worker {
        Worker::Gone => retire_home(home, &record, &dir),
        Worker::Ask | Worker::Skip => None,
    };
    remove_folder(&dir)?;
    done(events);
    let kept = left.map(|left| {
        format!(
            "its machine {}'s worker keeps its record: {left}",
            record.machine()
        )
    });
    Ok(Removed::AlreadyGone {
        left: std::iter::once(first)
            .chain(kept)
            .chain(unretired)
            .collect(),
    })
}

/// What a remove of Sandbox `record` leaves on its machine when that
/// machine is recorded `stopped` (no worker runs, and no daemon with it)
/// and the Sandbox may go by its records alone: its runtime a forced
/// `machine.stop` ended (`machine_stopped`), or the remove is forced. The
/// worker's own record and run folder of it stay on the machine until its
/// worker next starts, which removes them (`crate::record::sweep::worker_start`).
/// `None` on a machine whose calls run in this process, which this
/// process closes itself, and on a machine not recorded stopped; refused `Unavailable` on a stopped machine
/// without either, naming both ways on.
fn stopped_on(home: &Path, record: &SandboxRecord, force: bool) -> Result<Option<String>> {
    let machine = record.machine();
    let stopped = !layerfs_machine::runs_here(home, machine).unwrap_or(false)
        && layerfs_machine::record::machine::MachineRecord::read(home, machine)?
            .is_some_and(|on| on.recorded_state() == Some("stopped"));
    if !stopped {
        return Ok(None);
    }
    let (name, word) = (record.name(), shell_word(machine));
    if !force && !record.machine_stopped() {
        let refusal = refused(
            "Unavailable",
            format!(
                "machine {machine} is stopped, so Sandbox {name}'s daemon is not reached: \
                 `layerfs machine start {word}` lets the remove stop it, or `layerfs sandbox \
                 remove {} --force` removes its records here and leaves the rest to the \
                 machine's worker when it next starts",
                shell_word(name)
            ),
        );
        return Err(layerfs_home::reply::outcome::with_fix(
            refusal,
            format!("layerfs machine start {word}"),
        ));
    }
    Ok(Some(format!(
        "machine {machine} is stopped, so only the Sandbox's records here were removed and its \
         worker was not asked: its daemon ended with the machine, and the worker's own record \
         and run folder of it stay on the machine until its worker next starts, which removes \
         them"
    )))
}

/// What a remove of a Sandbox of project `project` on machine `machine`,
/// whose VM a live read found missing, leaves: its records went and nothing
/// on the machine was reached. The VM may come back (a provider listing can
/// miss it, and a live read mends the record then), so its daemon is not
/// proved stopped: no tombstone is written, and a mount intent it held stays
/// until the operator's repair settles it.
fn missing_vm(machine: &str, project: Option<&str>) -> String {
    let project = project.map_or_else(|| "<project>".to_owned(), shell_word);
    format!(
        "machine {machine}'s VM was found missing, so only the Sandbox's records were removed \
         and nothing on the machine was reached: its daemon and run folder were in that VM. A \
         provider that lists no such VM does not prove it gone, so no retired tombstone was \
         written and a mount intent the Sandbox held is not proven dead: `layerfs store \
         repair-mount-holders {project} <branch> list` shows it, and `settle --op <op> --force` \
         ends it once the VM is known gone"
    )
}

/// Whether [`forget`] asks the Sandbox's machine's worker to drop its own
/// record of it, and whether its runtime is confirmed gone.
#[derive(Clone, Copy)]
enum Worker {
    /// Asked once; a refusal is a sentence of `left`. Nothing was stopped.
    Ask,
    /// Not reached at all: the machine's record has no 2.0 name, so what
    /// runs on it is not known, or a live read found its VM missing, which
    /// does not prove its runtime gone (the VM may come back).
    Skip,
    /// Not reached: its runtime ended with its machine, recorded stopped
    /// ([`stopped_on`]), so the home's retired tombstone is written.
    Gone,
}

fn stopped_before_stop(home: &Path, name: &str, machine: &str, op: &Op) -> Result<Removed> {
    let _lock = layerfs_home::lock::home::take(home)?;
    let _sandbox = record::lock(home, name)?;
    if let Some(now) = SandboxRecord::read(home, name)? {
        now.with_last_op(op, "stopped", disk::now_ms())
            .write(home)?;
    }
    Err(layerfs_home::reply::outcome::stopped(
        Some(op.phase()),
        false,
        Some(machine),
    ))
}

/// Refuses a remove while another live operation holds Sandbox `record`
/// (`Busy`); a gone owner's intent (even if uncertain) never blocks removal.
fn clearable(record: &SandboxRecord) -> Result<()> {
    match record.op() {
        Some(op) if op.owner_alive() => record.free(),
        _ => Ok(()),
    }
}

/// Whether Sandbox `record`, which has no id, may have a daemon its create
/// started, which its remove then stops through the close a started one
/// takes: on a machine whose calls run in this process when its record
/// names one (`daemon`, which its own side writes before the create
/// records the id); on a machine with a worker, which keeps its own record
/// of it, once its create got past claiming the name (and was not stopped
/// before starting).
fn may_run(home: &Path, record: &SandboxRecord) -> bool {
    match layerfs_machine::runs_here(home, record.machine()).unwrap_or(false) {
        true => record.daemon().is_some(),
        false => match record.op() {
            Some(op) => op.phase() != "claim",
            None => !matches!(
                record
                    .last_op()
                    .filter(|v| v.get_text("name") == Some("sandbox.create"))
                    .and_then(|v| v.get_text("phase")),
                Some("claim" | "inspect" | "lock" | "export" | "send" | "unpack")
            ),
        },
    }
}

/// Removes Sandbox `record`, which has no id and no daemon its create may
/// have started ([`may_run`]): its create's outcome was not known, or its
/// process ended before recording one. The folder goes and the name is
/// free. The caller holds the home and Sandbox locks and has refused a
/// live create.
fn remove_unstarted(home: &Path, record: &SandboxRecord) -> Result<Removed> {
    let uncertain = (record.op()).is_some_and(|op| op.uncertain() && !op.owner_alive());
    let dir = record.dir(home);
    let unretired = retire_home(home, record, &dir);
    remove_folder(&dir)?;
    let mut left = Vec::new();
    if uncertain {
        left.push("its create's outcome was unknown: a Sandbox it may have started on its machine is not recorded here".to_owned());
    }
    left.extend(unretired);
    Ok(Removed::AlreadyGone { left })
}

/// Writes the home's retirement tombstone of Sandbox `record` before its home
/// record (folder `dir`) goes: best effort, its failure a sentence of `left`.
/// This is the tombstone of a worker's Sandbox, whose worker writes none. A
/// folder already gone was removed by the Sandbox's own side on `native`,
/// which wrote the tombstone first.
fn retire_home(home: &Path, record: &SandboxRecord, dir: &Path) -> Option<String> {
    match dir.exists() {
        true => record::retire_reported(home, record),
        false => None,
    }
}
