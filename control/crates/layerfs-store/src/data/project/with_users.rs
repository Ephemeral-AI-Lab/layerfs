//! The `project` calls that need this layer's reads of other entities:
//! `project.delete`, which retires a project in its Store and removes the
//! caller's home entry (spec §4), with the project-scope `Busy` checks of
//! the Sandboxes that use it; and the project reads, which take this
//! layer's machine state (`project.get`, `project.list`). The other
//! `project` calls are `layerfs-store`'s own.
use crate::data::project::record::intent::{self, DELETE, INIT};
use crate::data::project::record::project::ProjectRecord;
use crate::data::project::status::get;
use crate::data::project::status::list::{self, ProjectList};
use crate::StoreUsers;
use layerfs_home::names::ProjectRef;
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;

/// `project.get(project)`: one project, its state and main's head; its
/// Store's machine state is the inventory's.
pub fn get(home: &Path, project: &ProjectRef, users: &dyn StoreUsers) -> Outcome {
    get::get(home, project, &|home: &Path, machine: &str| {
        users.machine_state(home, machine)
    })
}

/// `project.list({ store, limit, cursor, with: stats })`.
pub fn list(home: &Path, request: &ProjectList, users: &dyn StoreUsers) -> Outcome {
    list::list(home, request, &|home: &Path, machine: &str| {
        users.machine_state(home, machine)
    })
}

/// `project.delete(project)`: retires the project in its Store and removes
/// the caller's home entry (spec §4), with the delete's `op` in the
/// project's record while it runs: a certain failure drops it, an unknown
/// outcome keeps it uncertain (`broken` `unresolved` until the delete is
/// run again). An Init that stopped part-way and never reached the Store
/// is cleared by removing its entry, and so is any entry whose project the
/// Store's own list does not hold (deleted from another home; the fix
/// `project doctor` names), and a real folder with no record at all
/// ([`intent::remove_unrecorded_entry`], `outcome: entry_removed`). An Init through a machine's worker whose
/// outcome is not known, recorded with no stack id, is resolved by that
/// Store's list, read once: retired there when it is listed. Settling such
/// an Init also removes the folder copy it sent ([`discard_copy`], spec
/// v20). Answers `{ ok, home_entry_kept,
/// outcome, deleted_at }`; a home entry it could not remove is kept for the
/// next run, the project being retired already.
pub fn delete(
    home: &Path,
    _events: &mut Events<'_>,
    project: &ProjectRef,
    users: &dyn StoreUsers,
) -> Outcome {
    let (store, name) = (project.store.as_str(), project.project.as_str());
    crate::admin::record::settle::clean_init_staged(home, store, Some(name))?;
    let Some(pin) = intent::begin(home, store, name, DELETE, "mark")? else {
        // No recorded identity and no retry. A concurrent Init can claim
        // the name now, so this path must never enter marker admission.
        let record = crate::admin::record::store::StoreRecord::read(home, store)?
            .ok_or_else(|| refused("NoSuchStore", format!("no Store named {store}")))?;
        (users.related().can_remove_project)(home, &project.to_string())?;
        let live = crate::data::project::status::live::projects(home, store, &record, false)?;
        if live.iter().any(|item| item.name == name) {
            return Err(refused("Unresolved", "live project has no home record"));
        }
        return match intent::remove_unrecorded_entry(home, store, name)? {
            true => Ok(entry_removed(layerfs_home::disk::now_ms())),
            false => Err(refused("NoSuchProject", format!("no project {project}"))),
        };
    };
    let claim = pin.claim();
    let prior = claim.and_then(|owner| owner.prior.as_ref());
    let left_init = prior.is_some_and(|op| op.name() == INIT && !op.owner_alive());
    let result = crate::data::project::delete::run::delete(home, &pin, project, users.related());
    let outcome = match (claim, result) {
        (Some(owner), Err(refusal)) if refusal.code == "NoSuchProject" => {
            // a list that cannot be read leaves the Store's answer and
            // the entry as they are
            let clear = left_init || unlisted(home, store, name).unwrap_or(false);
            let now = layerfs_home::disk::now_ms();
            match clear {
                true => owner.remove(home, store, name).map(|()| removed(now, true)),
                false => Err(refusal),
            }
        }
        (_, Ok(value)) => {
            let deleted_ms = value
                .get_int("deleted_ms")
                .unwrap_or_else(layerfs_home::disk::now_ms);
            Ok(removed(deleted_ms, value.get_bool("home_entry_removed")))
        }
        (_, Err(refusal)) => Err(refusal),
    };
    // Unlink already ended this claim. Looking the name up again could
    // clear an Init that another thread has started in the same process.
    if let Some(owner) = claim {
        match outcome {
            Ok(ref value) if !value.get_bool("home_entry_kept") => {}
            Err(error) => {
                // A pending receipt must keep the saved Init and its copy
                // address through a refusal. Without a receipt finish
                // restores the Init itself.
                let unknown =
                    (left_init || error.code == "Unknown").then_some(error.message.as_str());
                let settled = owner.finish(home, store, name, unknown);
                return Err(crate::admin::record::intent::with_settle(error, settled));
            }
            Ok(_) => {
                // A committed marker stays successful with home_entry_kept.
                let _ = owner.finish(home, store, name, None);
            }
        }
    }
    if let Some(init) = prior.filter(|_| left_init && outcome.is_ok()) {
        discard_copy(home, (store, name), init.args());
    }
    outcome
}

/// Removes the folder copy an Init whose owner is gone sent to a machine
/// (`args`: its `op`'s `{ copy, machine }`), once the delete that settles
/// that Init succeeded (spec v20): one `project.stage` `discard` there. A
/// copy its Init still reads is held by that Init, which removes it when it
/// ends, and is left. What was removed, and a removal that failed, is a
/// line of the home's `log/sweep.jsonl`; the delete's outcome does not
/// change.
fn discard_copy(home: &Path, (store, name): (&str, &str), args: &SdkValue) {
    use crate::admin::route::executor::{on_machine, Executor};
    use crate::data::project::frame::{StageFrame, StageStep};
    let (Some(copy), Some(machine)) = (args.get_text("copy"), args.get_text("machine")) else {
        return;
    };
    let frame = StageFrame {
        store: store.to_owned(),
        name: name.to_owned(),
        id: copy.to_owned(),
        step: StageStep::Discard,
    };
    let discarded = match on_machine(home, machine) {
        Ok(Executor::Worker(mut worker)) => {
            (worker.attempt("project.stage", frame.encode(), &mut |_| {}))
                .map_err(|unreached| unreached.0)
                .and_then(|outcome| outcome)
        }
        Ok(Executor::Local) => crate::data::project::init::staged::run(home, &frame),
        Err(refusal) => Err(refusal),
    };
    let shown = crate::data::project::init::send::left(machine, copy);
    let log =
        |outcome| layerfs_home::disk::log_swept(home, "init_copy", Path::new(&shown), &outcome);
    match discarded {
        Ok(out) if out.get_bool("discarded") => log(Ok(None)),
        // absent already, or held by the Init that still reads it
        Ok(_) => {}
        Err(refusal) => log(Err(refusal.message)),
    }
}

/// Whether the home records project `name` of Store `store` and the Store's
/// own list does not hold it, by the record's stack id or, for a record
/// without one, by its name (the `project.listed` comparison `project
/// doctor` makes, whose fix is `project delete`): an entry left by a delete
/// from another home, or by an Init that never reached the Store. A list
/// that cannot be read is its refusal.
fn unlisted(home: &Path, store: &str, name: &str) -> Result<bool, SdkRefusal> {
    let (Some(record), Some(project)) = (
        crate::admin::record::store::StoreRecord::read(home, store)?,
        ProjectRecord::read(home, store, name)?,
    ) else {
        return Ok(false);
    };
    let projects = crate::data::project::status::live::projects(home, store, &record, false)?;
    Ok(crate::data::project::status::live::find(&project, name, &projects).is_none())
}

/// The delete's answer for an entry with no record: nothing was in a
/// Store to retire, so `outcome` says only the entry went.
fn entry_removed(deleted_ms: i64) -> SdkValue {
    answer(deleted_ms, true, "entry_removed")
}

/// The delete's answer.
fn removed(deleted_ms: i64, home_entry_removed: bool) -> SdkValue {
    answer(deleted_ms, home_entry_removed, "deleted")
}

/// `{ ok, home_entry_kept, outcome, deleted_at }`.
fn answer(deleted_ms: i64, home_entry_removed: bool, outcome: &str) -> SdkValue {
    SdkValue::map([
        ("ok", SdkValue::Bool(true)),
        ("home_entry_kept", SdkValue::Bool(!home_entry_removed)),
        ("outcome", SdkValue::text(outcome)),
        (
            "deleted_at",
            SdkValue::Text(layerfs_home::reply::time::iso(deleted_ms)),
        ),
    ])
}
