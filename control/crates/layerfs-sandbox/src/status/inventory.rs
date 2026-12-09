//! What exists in the home and how it relates (#536 §5 "Derived, never
//! stored", §9.2): reads by name, the relationships no record stores
//! (machine → its sqlite Stores, its Sandboxes and the old Firecracker
//! records it hosted; Store → its projects' Sandboxes; project → its
//! Sandboxes), and the checks the calls that need them make. Layout 3
//! keeps each Sandbox at `sandbox/<name>/`: a Sandbox by name is one read;
//! only the relationships (by machine, Store or project) list `sandbox/*`.
use crate::record::built_ins::is_host;
use crate::record::WorkspaceRecord;
use crate::status::state::remove_fix;
use layerfs_home::disk::paths;
use layerfs_home::reply::outcome::{failed, refused, shell_word, with_fix, with_next};
use layerfs_home::reply::state::State;
use layerfs_machine::record::machine::{Holders, MachineRecord};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store::admin::open::lease;
use layerfs_store::admin::record::store::StoreRef;
use std::path::Path;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// The folder names under `dir`, sorted; none when it is absent.
fn names(dir: &Path) -> Result<Vec<String>> {
    paths::names(dir).map_err(failed)
}

pub use layerfs_store::admin::record::store::stores;

/// Every machine record, by name.
pub fn machines(home: &Path) -> Result<Vec<MachineRecord>> {
    let mut found = Vec::new();
    for machine in names(&home.join("machine"))? {
        found.extend(MachineRecord::read(home, &machine)?);
    }
    Ok(found)
}

pub use crate::record::{sandbox, sandboxes};

/// The state of machine `name` from the home's records alone, with no
/// probe (call surface 2.0): its record's ([`MachineRecord::status`]), its
/// platform checked against the ones 2.0 removed, the `fix` of an outdated
/// worker forced while Sandboxes are recorded on it; with no record,
/// `native` is ready, `docker` stopped and any other `broken` `missing`.
/// What the home's tree, a Store's or Sandbox's `blocked_by` and the
/// doctor say of a machine, as `machine list` and `machine get` do.
/// A record with no 2.0 name, or whose VM a live read found gone, shows
/// the line that removes what is recorded on it first ([`Held`]); its
/// Stores and old Firecracker records are read for it alone.
pub fn machine_state(home: &Path, name: &str, record: Option<&MachineRecord>) -> Result<State> {
    let held = match record {
        Some(record) if record.gone() => Held::read(home, name)?,
        Some(_) => Held {
            sandboxes: sandboxes_on(home, name)?,
            ..Held::default()
        },
        None => Held::default(),
    };
    Ok(machine_state_with(name, record, held.holders()))
}

/// [`machine_state`] with what is recorded on it already read (the
/// Sandboxes always; the Stores and old Firecracker records when its
/// record has no 2.0 name).
pub fn machine_state_with(name: &str, record: Option<&MachineRecord>, held: Holders<'_>) -> State {
    let Some(record) = record else {
        return layerfs_machine::status::state::unrecorded(name);
    };
    let platform = record.platform_name().unwrap_or("");
    let removed = layerfs_machine::table::removed::removed_reason(platform).is_some();
    record.status_held(removed, held)
}

/// What is recorded on a machine, by name: its sqlite Stores, its
/// Sandboxes and the old Firecracker records it hosted, as its remove's
/// `InUse` refusal and the `fix` of a record with no 2.0 name name them.
#[derive(Debug, Default)]
pub struct Held {
    /// The sqlite Stores whose record names the machine.
    pub stores: Vec<String>,
    /// The Sandboxes whose record names the machine.
    pub sandboxes: Vec<String>,
    /// The old Firecracker machine records naming it as their host.
    pub hosted: Vec<String>,
}

impl Held {
    /// What is recorded on machine `name` in `home`.
    pub fn read(home: &Path, name: &str) -> Result<Self> {
        Ok(Self {
            stores: stores_on(home, name)?,
            sandboxes: sandboxes_on(home, name)?,
            hosted: hosted_on(home, name)?,
        })
    }

    /// The names, as the machine crate takes them.
    pub fn holders(&self) -> Holders<'_> {
        Holders {
            sandboxes: &self.sandboxes,
            stores: &self.stores,
            hosted: &self.hosted,
        }
    }

    /// Whether nothing is recorded on it.
    pub fn is_empty(&self) -> bool {
        self.stores.is_empty() && self.sandboxes.is_empty() && self.hosted.is_empty()
    }
}

/// The sqlite Stores whose record names machine `machine`. A Store record
/// of a kind LayerFS does not write is refused, as before.
pub fn stores_on(home: &Path, machine: &str) -> Result<Vec<String>> {
    let mut on = Vec::new();
    for store in stores(home)? {
        if let StoreRef::Sqlite {
            machine: placed, ..
        } = store.store_ref()?
        {
            if placed == machine {
                on.push(store.name().to_owned());
            }
        }
    }
    Ok(on)
}

/// The Sandboxes whose record names machine `machine`; the host
/// environment only while a daemon of it runs (H-5: one whose daemons all
/// ended itself idle holds its machine no longer).
pub fn sandboxes_on(home: &Path, machine: &str) -> Result<Vec<String>> {
    let on = sandboxes(home)?.into_iter();
    let on = on.filter(|sandbox| sandbox.machine() == machine);
    let on = on.filter(|sandbox| !crate::record::built_ins::idle(home, sandbox));
    Ok(on.map(|sandbox| sandbox.name().to_owned()).collect())
}

/// The old Firecracker machine records (a platform removed in 2.0) that
/// name Lima machine `machine` as their host: their microVMs' folders and
/// data disks are still on its data disk.
pub fn hosted_on(home: &Path, machine: &str) -> Result<Vec<String>> {
    let hosted = machines(home)?.into_iter().filter(
        |record| matches!(record.field("host"), Some(SdkValue::Text(host)) if host == machine),
    );
    Ok(hosted.map(|record| record.name().to_owned()).collect())
}

/// The Sandboxes, of any machine, in which a daemon of Store `store` runs
/// or is starting (records layout 4: their home records' `daemons`, D6).
pub fn sandboxes_of_store(home: &Path, store: &str) -> Result<Vec<String>> {
    // a host daemon that ended itself idle holds its Store no longer (H-5)
    let of = (sandboxes(home)?.into_iter())
        .filter(|sandbox| crate::record::built_ins::holds(home, sandbox, store));
    Ok(of.map(|sandbox| sandbox.name().to_owned()).collect())
}

/// `store.detach`: refused `InUse` while a Sandbox of Store `store`'s
/// projects is on machine `machine`, naming how many and which (next field
/// `sandboxes`), with the fix that removes them and detaches the machine.
pub fn store_idle_on(home: &Path, store: &str, machine: &str) -> Result<()> {
    let on: Vec<String> = sandboxes(home)?
        .into_iter()
        .filter(|sandbox| sandbox.machine() == machine)
        .filter(|sandbox| crate::record::built_ins::holds(home, sandbox, store))
        .map(|sandbox| sandbox.name().to_owned())
        .collect();
    if on.is_empty() {
        return Ok(());
    }
    let message = format!(
        "{} Sandbox(es) of Store {store}'s projects run on machine {machine}: {}",
        on.len(),
        on.join(", ")
    );
    let detach = format!(
        "layerfs store detach {} --machine {}",
        shell_word(store),
        shell_word(machine)
    );
    let refusal = in_use(message, related("sandbox", &on));
    let refusal = with_next(refusal, "sandboxes", listed(&on));
    Err(then(home, Some(store), refusal, &on, &detach))
}

/// The Sandboxes that may hold a Workspace of project `project`
/// (`<store>/<project>`): one whose folder in this home records such a
/// Workspace, and one with a daemon of its Store whose Workspace records
/// are its machine's worker's, not this home's (records layout 4).
pub fn sandboxes_of_project(home: &Path, project: &str) -> Result<Vec<String>> {
    let store = project.split_once('/').map_or("", |(store, _)| store);
    let mut of = Vec::new();
    for sandbox in sandboxes(home)? {
        if !crate::record::built_ins::holds(home, &sandbox, store) {
            continue;
        }
        let here = layerfs_machine::runs_here(home, sandbox.machine()).unwrap_or(false);
        let holds = !here
            || (crate::record::discovery::workspaces(&sandbox.dir(home))?.iter())
                .any(|(_, workspace)| workspace.qualified().as_deref() == Some(project));
        if holds {
            of.push(sandbox.name().to_owned());
        }
    }
    Ok(of)
}

/// `machine.remove`: refused `InUse` while the machine holds Stores,
/// Sandboxes or old Firecracker records it hosted (removing it would delete
/// their microVMs' disks; forgetting those records first lets it go);
/// `detail.related` lists them (#536 §10b), and the next fields `stores`,
/// `sandboxes` and `machines` name each kind that holds it. Held by
/// Sandboxes alone, its `fix` removes them, then the machine; a stopped
/// machine (its record says so) gets none, since `sandbox remove` cannot
/// reach a daemon on it. A machine whose record has no 2.0 name gets the
/// whole chain (RV3 FAIL 1): each Sandbox's and Store's remove, then each
/// old Firecracker record's, then the machine's, every one of which takes
/// records alone. A PostgreSQL Store is on no machine and holds none.
pub fn can_remove_machine(home: &Path, name: &str) -> Result<()> {
    let held = Held::read(home, name)?;
    if held.is_empty() {
        return Ok(());
    }
    let Held {
        stores,
        sandboxes,
        hosted,
    } = &held;
    let parts = [
        ("Stores", "stores", stores),
        ("Sandboxes", "sandboxes", sandboxes),
        ("old Firecracker machines", "machines", hosted),
    ];
    let holds: Vec<String> = (parts.iter())
        .filter(|(_, _, names)| !names.is_empty())
        .map(|(kind, _, names)| format!("{kind} {}", names.join(", ")))
        .collect();
    let mut message = format!("machine {name} holds {}", holds.join("; "));
    let record = MachineRecord::read(home, name)?;
    // a record without a 2.0 name, or whose VM is gone (area 10): each
    // holder's remove takes its records alone (nothing on the machine is
    // reached), so the fix forgets them, then the machine
    let nameless = record.as_ref().is_some_and(MachineRecord::gone);
    if nameless {
        let why = match record.as_ref().is_some_and(MachineRecord::nameless) {
            true => "its record has no 2.0 name",
            false => "its VM is gone",
        };
        message.push_str(&format!(
            "; {why}, so removing each of them forgets its records alone"
        ));
    }
    // a stopped machine's Sandboxes cannot be removed: `sandbox remove`
    // reaches their daemons only while it runs, so no removal is offered
    let stopped =
        !nameless && record.is_some_and(|machine| machine.recorded_state() == Some("stopped"));
    if stopped && !sandboxes.is_empty() {
        message.push_str(
            "; it is stopped, and `layerfs sandbox remove` reaches a Sandbox's daemon only while it runs",
        );
    }
    let mut listed_held = related("store", stores);
    listed_held.extend(related("sandbox", sandboxes));
    listed_held.extend(related("machine", hosted));
    let mut refusal = in_use(message, listed_held);
    for (_, field, names) in parts.iter().filter(|(_, _, names)| !names.is_empty()) {
        refusal = with_next(refusal, field, listed(names));
    }
    if nameless {
        // the one line every view of such a machine shows as its fix
        let chain = layerfs_machine::record::machine::no_vm_name_fix(name, held.holders());
        refusal = with_fix(refusal, chain);
    } else if stores.is_empty() && hosted.is_empty() && !stopped {
        // Sandboxes alone: removing them lets the machine go, when it runs
        let last = format!("layerfs machine remove {}", shell_word(name));
        refusal = then(home, None, refusal, sandboxes, &last);
    }
    Err(refusal)
}

/// `machine.stop`: refused `InUse` while a Sandbox is recorded on machine
/// `name`; `detail.related` lists them as `{kind: "sandbox", name}`, the
/// next field `sandboxes` names them, and the `fix` removes each (a
/// `sandbox remove` refuses while Workspaces are mounted) and stops the
/// machine. Under the home lock.
pub fn can_stop_machine(home: &Path, name: &str) -> Result<()> {
    let sandboxes = sandboxes_on(home, name)?;
    if sandboxes.is_empty() {
        return Ok(());
    }
    let message = format!(
        "machine {name} runs {}: remove {} first, or stop it with --force",
        sandboxes_named(&sandboxes),
        if sandboxes.len() == 1 { "it" } else { "them" }
    );
    let refusal = in_use(message, related("sandbox", &sandboxes));
    let refusal = with_next(refusal, "sandboxes", listed(&sandboxes));
    let stop = format!("layerfs machine stop {}", shell_word(name));
    Err(then(home, None, refusal, &sandboxes, &stop))
}

/// `Sandbox a` or `Sandboxes a, b`.
fn sandboxes_named(sandboxes: &[String]) -> String {
    match sandboxes {
        [one] => format!("Sandbox {one}"),
        many => format!("Sandboxes {}", many.join(", ")),
    }
}

/// `names` as a list value.
fn listed(names: &[String]) -> SdkValue {
    SdkValue::List(names.iter().map(SdkValue::text).collect())
}

/// `refusal` with a `fix`: one shell line, `layerfs sandbox remove` of
/// each of `sandboxes`, then `last` when there is one, joined by `&&`. The
/// host environment is never removed, so it has no remove step: what frees
/// it is said instead. A host daemon (of Store `store`, or of any Store
/// when `None`) that is gone holds only through the Workspace records it
/// left ([`left_behind`]): the message names them (next field
/// `workspaces`) and the fix unmounts each, `layerfs workspace unmount
/// host:<name>` (`host:<id>` for one with no name), which forgets it; no
/// fix when one holds changes ([`kept_by_gone`]: only `--discard`, which
/// drops them, frees it). A host daemon that runs, or is not proven gone, adds
/// [`HOST_NOTE`] and no `last` step (it would be refused too); a fix that
/// would only have `last` then is none.
///
/// [`left_behind`]: crate::record::built_ins::left_behind
fn then(
    home: &Path,
    store: Option<&str>,
    refusal: SdkRefusal,
    sandboxes: &[String],
    last: &str,
) -> SdkRefusal {
    let host = sandboxes.iter().any(|s| is_host(s));
    let (kept, live) = if host {
        host_holders(home, store)
    } else {
        (Vec::new(), false)
    };
    let (mut refusal, unmounts) = kept_by_gone(refusal, &kept);
    if live {
        refusal.message.push_str(HOST_NOTE);
    }
    let Some(unmounts) = unmounts else {
        return refusal;
    };
    let removes = (sandboxes.iter())
        .filter(|s| !is_host(s))
        .map(|s| remove_fix(s));
    let steps: Vec<String> = (unmounts.into_iter())
        .chain(removes)
        .chain((!last.is_empty() && !live).then(|| last.to_owned()))
        .collect();
    let only_last = steps.len() == 1 && !last.is_empty() && steps[0] == last;
    if steps.is_empty() || (only_last && host) {
        return refusal;
    }
    with_fix(refusal, steps.join(" && "))
}

/// `refusal` naming the Workspaces each gone host daemon of `kept` left
/// (its Store, their records, each with whether its overlay holds changes):
/// in the message and the next field `workspaces` (`host:<name>`, or
/// `host:<id>` for one with no name), with the unmount of each, which
/// forgets it (`layerfs workspace unmount host:<name>`), as the steps
/// returned. One whose overlay holds changes refuses that unmount `Dirty`,
/// and only `--discard`, which drops them, frees it: then the message says
/// so, the next field `unsaved` names them, and `None` is returned, so the
/// refusal has no fix (a fix never drops changes).
fn kept_by_gone(refusal: SdkRefusal, kept: &[Left]) -> (SdkRefusal, Option<Vec<String>>) {
    let mut refusal = refusal;
    let mut unmounts = Vec::new();
    let mut names = Vec::new();
    let mut unsaved = Vec::new();
    let handle = |w: &WorkspaceRecord| format!("host:{}", w.name().or(w.id()).unwrap_or_default());
    for (store, workspaces) in kept {
        let shown: Vec<String> = workspaces.iter().map(|(w, _)| handle(w)).collect();
        refusal.message.push_str(&format!(
            "; the host environment's daemon of Store {store} is gone and Workspaces \
             of it remain ({}): unmounting them forgets them",
            shown.join(", ")
        ));
        let changed: Vec<String> = (workspaces.iter())
            .filter(|(_, changes)| *changes)
            .map(|(w, _)| handle(w))
            .collect();
        if !changed.is_empty() {
            let discards: Vec<String> = (changed.iter())
                .map(|name| format!("`layerfs workspace unmount {} --discard`", shell_word(name)))
                .collect();
            refusal.message.push_str(&format!(
                " (changes are left in the overlay of each of {}: some may be changes no \
                 Commit took, which no call can take any more; only {}, which drops them, \
                 forgets each)",
                changed.join(", "),
                discards.join(", ")
            ));
        }
        unmounts.extend(
            (shown.iter()).map(|name| format!("layerfs workspace unmount {}", shell_word(name))),
        );
        names.extend(shown);
        unsaved.extend(changed);
    }
    if !names.is_empty() {
        refusal = with_next(refusal, "workspaces", listed(&names));
    }
    if !unsaved.is_empty() {
        refusal = with_next(refusal, "unsaved", listed(&unsaved));
        return (refusal, None);
    }
    (refusal, Some(unmounts))
}

/// `refusal` with the fix that frees each of `sandboxes` ([`then`] with
/// no last step): each other Sandbox removed, the Workspaces a gone host
/// daemon left unmounted, and [`HOST_NOTE`] while a host daemon holds
/// (the home move's).
pub fn freed_by(home: &Path, refusal: SdkRefusal, sandboxes: &[String]) -> SdkRefusal {
    then(home, None, refusal, sandboxes, "")
}

/// A gone host daemon's Store and the Workspace records it left, each with
/// whether its overlay holds changes (`discovery::overlay_left`; one that
/// cannot be read is taken to).
type Left = (String, Vec<(WorkspaceRecord, bool)>);

/// What holds through the host environment (its daemon of Store `store`,
/// or each when `None`): the gone daemons' Stores with the Workspace
/// records each left, and whether any other daemon of it holds (runs, or
/// is not proven gone).
fn host_holders(home: &Path, store: Option<&str>) -> (Vec<Left>, bool) {
    use crate::record::built_ins;
    let Ok(Some(record)) = sandbox(home, layerfs_home::names::HOST_ENVIRONMENT) else {
        return (Vec::new(), true);
    };
    let directory = record.dir(home);
    let mut kept = Vec::new();
    let mut live = false;
    for held in record.stores() {
        let held = held.as_str();
        if store.is_some_and(|store| store != held) || !built_ins::holds(home, &record, held) {
            continue;
        }
        match built_ins::left_behind(&directory, held) {
            Some(workspaces) => {
                let changes = |w: &WorkspaceRecord| {
                    crate::record::discovery::overlay_left(&directory, held, w).unwrap_or(true)
                };
                let workspaces = (workspaces.into_iter())
                    .map(|w| (changes(&w), w))
                    .map(|(changed, w)| (w, changed))
                    .collect();
                kept.push((held.to_owned(), workspaces));
            }
            None => live = true,
        }
    }
    (kept, live)
}

/// What frees an entity the host environment holds: it is never removed,
/// and its daemons end by themselves once idle (H-5).
const HOST_NOTE: &str = "; the host environment is never removed: unmount its Workspaces \
     (`layerfs workspace list --sandbox host`) and its daemons end by themselves once idle";

/// `{kind, name}` for each of `names`, as `detail.related` lists them.
fn related(kind: &str, names: &[String]) -> Vec<SdkValue> {
    let entry = |name: &String| {
        SdkValue::map([
            ("kind", SdkValue::text(kind)),
            ("name", SdkValue::text(name)),
        ])
    };
    names.iter().map(entry).collect()
}

/// `InUse` with `message`, `detail.related` listing what holds the entity.
fn in_use(message: String, related: Vec<SdkValue>) -> SdkRefusal {
    let mut refusal = refused("InUse", message);
    refusal.detail = SdkValue::map([("related", SdkValue::List(related))]);
    refusal
}

/// `machine.update`: refused `InUse` while Sandboxes run on machine `name`
/// (a running Sandbox keeps the image and settings it started with); the
/// next field `sandboxes` names them and the `fix` removes them.
pub fn can_change_machine(home: &Path, name: &str) -> Result<()> {
    let running = sandboxes_on(home, name)?;
    if running.is_empty() {
        return Ok(());
    }
    let refusal = refused(
        "InUse",
        match running.as_slice() {
            [one] => format!("Sandbox {one} runs on machine {name}: remove it before changing it"),
            many => format!(
                "Sandboxes {} run on machine {name}: remove them before changing it",
                many.join(", ")
            ),
        },
    );
    let refusal = with_next(refusal, "sandboxes", listed(&running));
    Err(then(home, None, refusal, &running, ""))
}

/// `project.delete`: refused `Busy` while a Sandbox of `project`
/// (`<store>/<project>`) is recorded, so a live Sandbox cannot outlive its
/// project's Store rows. The `detail` is spec §10's `{entity: {kind:
/// "project", name}, phase: null, op: null}`, and `related` lists the
/// Sandboxes as `{kind, name}`; an unreachable Sandbox is still a live user
/// and keeps holding. The host environment held through a gone daemon's
/// Workspaces of `project` names them (next field `workspaces`), and when it alone holds
/// the `fix` unmounts them.
pub fn can_remove_project(home: &Path, project: &str) -> Result<()> {
    let sandboxes = sandboxes_of_project(home, project)?;
    if sandboxes.is_empty() {
        return Ok(());
    }
    let message = match sandboxes.as_slice() {
        [sandbox] => format!("Sandbox {sandbox} of {project} is running"),
        many => format!("Sandboxes {} of {project} are running", many.join(", ")),
    };
    let mut refusal = refused("Busy", message);
    refusal.detail = SdkValue::map([
        (
            "entity",
            SdkValue::map([
                ("kind", SdkValue::text("project")),
                ("name", SdkValue::text(project)),
            ]),
        ),
        ("phase", SdkValue::Null),
        ("op", SdkValue::Null),
        ("related", SdkValue::List(related("sandbox", &sandboxes))),
    ]);
    // the host environment held only through a gone daemon's Workspaces
    // of this project: their unmount frees it
    if sandboxes.iter().any(|s| is_host(s)) {
        let store = project.split_once('/').map_or("", |(store, _)| store);
        let (kept, live) = host_holders(home, Some(store));
        let of_project = |workspaces: &Vec<(WorkspaceRecord, bool)>| {
            (workspaces.iter())
                .filter(|(w, _)| w.qualified().as_deref() == Some(project))
                .cloned()
                .collect::<Vec<_>>()
        };
        let kept: Vec<_> = (kept.iter())
            .map(|(store, workspaces)| (store.clone(), of_project(workspaces)))
            .filter(|(_, workspaces)| !workspaces.is_empty())
            .collect();
        let (named, unmounts) = kept_by_gone(refusal, &kept);
        refusal = named;
        let unmounts = unmounts.unwrap_or_default();
        if !live && sandboxes.len() == 1 && !unmounts.is_empty() {
            refusal = with_fix(refusal, unmounts.join(" && "));
        }
    }
    Err(refusal)
}

/// `store.move`, `store.remove`, `store.disconnect` and
/// `backup.restore`: refused `InUse` while
/// another live process holds Store `store` (its lease) or a Sandbox of one
/// of its projects is recorded; `detail.related` lists them as `{kind:
/// "lease", name: <pid>}` and `{kind: "sandbox", name}`, the next field
/// `sandboxes` names the Sandboxes, and when nothing else holds it the
/// `fix` removes them. Under the home lock and the Store's lock (it
/// removes stale leases).
pub fn store_idle(home: &Path, store: &str) -> Result<()> {
    store_idle_with(home, store, None)
}

pub(crate) fn store_idle_with(
    home: &Path,
    store: &str,
    owner: Option<&lease::Owner>,
) -> Result<()> {
    let holders = lease::holders_except(home, store, owner)?;
    let sandboxes = sandboxes_of_store(home, store)?;
    let mut why = Vec::new();
    if !holders.is_empty() {
        let pids: Vec<String> = holders.iter().map(u32::to_string).collect();
        why.push(match pids.as_slice() {
            [one] => format!("Store {store} is open in process {one}"),
            many => format!("Store {store} is open in processes {}", many.join(", ")),
        });
    }
    if !sandboxes.is_empty() {
        let names = sandboxes.join(", ");
        why.push(format!("Store {store} has running Sandboxes: {names}"));
    }
    if why.is_empty() {
        // free: the host environment forgets a daemon of it that ended
        return crate::record::built_ins::forget_held_by_none(home, store);
    }
    let pids: Vec<String> = holders.iter().map(u32::to_string).collect();
    let mut held = related("lease", &pids);
    held.extend(related("sandbox", &sandboxes));
    let mut refusal = in_use(why.join("; "), held);
    if !sandboxes.is_empty() {
        refusal = with_next(refusal, "sandboxes", listed(&sandboxes));
    }
    // Sandboxes alone: removing them frees the Store
    if holders.is_empty() {
        refusal = then(home, Some(store), refusal, &sandboxes, "");
    }
    Err(refusal)
}
