//! The operation a project's record holds while an Init or a delete of the
//! project runs (call surface 2.0): the `op` of `layerfs_home::record::intent`, in
//! `store/<store>/project/<name>/record.json`, so `project list` and
//! `project get` can answer `busy` while it runs and `broken` `unresolved`
//! once its owner is gone with its outcome unknown.
//!
//! An Init claims the project's entry before its first effect: the folder
//! and a record holding the Init's `op`, under the home's lock, so a project
//! being imported is listed (`busy`) and a second Init of the name is
//! refused `NameTaken` at once. Success writes the finished record without
//! the `op`; a certain failure removes the entry; an uncertain one keeps it
//! with the `op` marked uncertain. A delete records its `op` on the record
//! it deletes: success removes the entry with it, a certain failure drops
//! the `op`, an uncertain one keeps it marked uncertain.
use crate::data::project::delete::run::Intent;
use crate::data::project::init::sqlite::make_entry;
use crate::data::project::record::project::ProjectRecord;
use layerfs_home::disk::paths;
use layerfs_home::lock::home;
use layerfs_home::record::intent::{Op, Standing, FIELD};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// The operation name an Init records.
pub const INIT: &str = "project.init";
/// The operation name a delete records.
pub const DELETE: &str = "project.delete";

/// The record of project `name` of Store `store` with `op` set.
fn holding(record: ProjectRecord, op: &Op) -> ProjectRecord {
    record.with(FIELD, op.to_record().clone())
}

/// Whether the record of project `name` of Store `store` holds an Init
/// this process runs: the entry an Init of this process claimed, which its
/// add then fills.
pub fn claimed(home: &Path, store: &str, name: &str) -> Result<bool> {
    let record = ProjectRecord::read(home, store, name)?;
    let op = record.and_then(|record| record.op());
    Ok(op.is_some_and(|op| op.name() == INIT && op.mine()))
}

/// Claims project `name` of Store `store` for an Init of this process:
/// under the home's lock its entry folder is made and its record written
/// holding the Init's `op` at `phase`. An entry already there is
/// `NameTaken` with its `home` source.
pub fn claim(home: &Path, store: &str, name: &str, phase: &str) -> Result<()> {
    claim_with(home, store, name, phase, SdkValue::Null)
}

/// [`claim`] recording initial `args` (such as source `folder`) on the Init's `op`.
pub fn claim_with(home: &Path, store: &str, name: &str, phase: &str, args: SdkValue) -> Result<()> {
    let _lock = home::take(home)?;
    make_entry(home, store, name)?;
    let op = Op::begin(INIT, phase, args)?;
    let fields = SdkValue::map([("name", SdkValue::text(name))]);
    let record = ProjectRecord::from_record(store, name, fields);
    holding(record, &op).write(home)
}

/// Begins operation `call` (a delete) at `phase` on the record of project
/// `name` of Store `store`, when there is one: refused `Busy` while
/// another live process's operation holds it; one whose owner is gone is
/// replaced (running the delete again is what clears it). Returns the record
/// it claimed, including any interrupted Init. Otherwise pin any retry receipt under this lock.
pub fn begin(
    home: &Path,
    store: &str,
    name: &str,
    call: &str,
    phase: &str,
) -> Result<(Option<ProjectRecord>, Option<Intent>)> {
    let _lock = home::take(home)?;
    let Some(record) = ProjectRecord::read(home, store, name)? else {
        return Ok((None, Intent::read(home, store, name)?));
    };
    if let Some(held) = record.op() {
        if held.standing() == Standing::Running && !held.mine() {
            let project = format!("{store}/{name}");
            held.blocks("project", &project, "project get", "project delete")?;
        }
    }
    holding(record.clone(), &Op::begin(call, phase, SdkValue::Null)?).write(home)?;
    Ok((Some(record), None))
}

/// Moves the operation this process holds on the project to `phase`.
pub fn phase(home: &Path, store: &str, name: &str, phase: &str) -> Result<()> {
    let _lock = home::take(home)?;
    let Some(record) = ProjectRecord::read(home, store, name)? else {
        return Ok(());
    };
    match record.op() {
        Some(op) if op.mine() => holding(record, &op.at(phase)).write(home),
        _ => Ok(()),
    }
}

/// Moves the operation this process holds on the project to `phase`,
/// recording `args` with it: what settling it needs once its owner is gone
/// (an Init's folder copy on a machine, `{ copy, machine }`).
pub fn phase_with(home: &Path, store: &str, name: &str, phase: &str, args: SdkValue) -> Result<()> {
    let _lock = home::take(home)?;
    let Some(record) = ProjectRecord::read(home, store, name)? else {
        return Ok(());
    };
    match record.op() {
        Some(op) if op.mine() => holding(record, &op.at(phase).with_args(args)).write(home),
        _ => Ok(()),
    }
}

/// Drops the operation this process holds from the project's record, when
/// the record is still there.
pub fn end(home: &Path, store: &str, name: &str) -> Result<()> {
    let _lock = home::take(home)?;
    let Some(record) = ProjectRecord::read(home, store, name)? else {
        return Ok(());
    };
    match record.op() {
        Some(op) if op.mine() => record.without(FIELD).write(home),
        _ => Ok(()),
    }
}

/// Marks the operation this process holds on the project uncertain, and
/// when `log` appends it to `log/uncertain.jsonl` (an Init through a worker
/// has logged its copy's line already): its owner's end leaves the project
/// `broken` `unresolved`. A later write can settle an interrupted Init
/// against the Store. A pending delete can be resumed.
pub fn uncertain(home: &Path, store: &str, name: &str, message: &str, log: bool) -> Result<()> {
    let _lock = home::take(home)?;
    let Some(record) = ProjectRecord::read(home, store, name)? else {
        return Ok(());
    };
    match record.op() {
        Some(op) if op.mine() => {
            let op = op.as_uncertain().unowned();
            if log {
                op.log_uncertain(home, "project", &format!("{store}/{name}"), message);
            }
            holding(record, &op).write(home)
        }
        _ => Ok(()),
    }
}

/// Removes the entry an Init of this process claimed, after a certain
/// failure: only while its record still holds that Init's `op`.
pub fn abandon(home: &Path, store: &str, name: &str) -> Result<()> {
    let _lock = home::take(home)?;
    match claimed(home, store, name)? {
        true => remove_entry(home, store, name),
        false => Ok(()),
    }
}

/// Removes project `name` of Store `store`'s home entry, record and all:
/// what `project delete` does to the entry of an Init that never reached
/// the Store. An entry already gone is removed.
pub fn remove_entry(home: &Path, store: &str, name: &str) -> Result<()> {
    let _lock = home::take(home)?;
    let entry = paths::project_dir(home, store, name);
    match std::fs::remove_dir_all(&entry) {
        Ok(()) => {
            layerfs_home::record::generation::moved_above(&entry);
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(layerfs_home::reply::outcome::failed(error)),
    }
}

/// Removes project `name` of Store `store`'s home entry when it is a real
/// folder with no record: the leftover of an Init that stopped between its
/// folder and its record, of a record removed by hand, or of a delete made
/// from another home. Decided under the home's lock, so an Init's claim
/// (folder and record together, under the same lock) is never taken for
/// one. Answers whether it removed the entry; a symlink, a file, a missing
/// entry and an entry on record (readable or not) are left alone.
pub fn remove_unrecorded_entry(home: &Path, store: &str, name: &str) -> Result<bool> {
    let _lock = home::take(home)?;
    let entry = paths::project_dir(home, store, name);
    let folder = std::fs::symlink_metadata(&entry)
        .is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink());
    if !folder || !matches!(ProjectRecord::read(home, store, name), Ok(None)) {
        return Ok(false);
    }
    remove_entry(home, store, name)?;
    Ok(true)
}

/// Settles an Init's claim by its outcome. Success keeps what the Init
/// wrote. A refusal before the Init reached the Store (its `op` still at
/// `check` or `send`) is certain whatever its code, and removes the
/// claimed entry. One after it (`install`) is uncertain when it is
/// `Unknown`, or `Failed` when `local` (a local add keeps its entry for
/// diagnosis on a failure it cannot classify): its `op` is marked
/// uncertain, and logged when `local` (a worker's Init logged its copy's
/// line). Any other refusal is certain and removes the entry. A copy sent
/// to a machine is recorded `init_staged` first; when that record cannot
/// be written the entry is kept (its `op` uncertain, for the next call to
/// settle). Answers the Init's own `outcome`: a settle that fails never
/// replaces it, so an `Unknown` stays `Unknown`; the failure is answered
/// beside it (S4), in the message and as `detail.settle { code, message }`.
/// A `Stopped` that already carries `detail.settle` (a worker Init stopped
/// before its request, whose copy could not be discarded or recorded or
/// whose entry could not be removed, `init/run.rs` `stopped_with`) is
/// answered as it is and its entry left as that failure left it: settling
/// it again could remove the entry of a copy nothing records. Its `op` is
/// marked uncertain and no longer this process's here ([`uncertain`]), so
/// another process's call settles it while this one goes on (a Node SDK or
/// MCP process); when even that cannot be written it stays this process's
/// until it ends, the next call settles it then, and the mark's failure is
/// answered beside the first (`; marking it uncertain failed too: …`;
/// #373 review 1).
pub fn settle_init<T>(
    home: &Path,
    store: &str,
    name: &str,
    outcome: Result<T>,
    local: bool,
) -> Result<T> {
    let Err(refusal) = outcome else {
        return outcome;
    };
    if refusal.code == "Stopped" && refusal.detail.get("settle").is_some() {
        return Err(
            match uncertain(home, store, name, &refusal.message, false) {
                Ok(()) => refusal,
                Err(failure) => crate::admin::record::intent::beside(
                    refusal,
                    crate::admin::record::intent::Beside::Mark,
                    &failure,
                ),
            },
        );
    }
    match settle_refused(home, store, name, &refusal, local) {
        Ok(()) => Err(refusal),
        Err(failure) => Err(crate::admin::record::intent::beside(
            refusal,
            crate::admin::record::intent::Beside::Settle,
            &failure,
        )),
    }
}

/// [`settle_init`] for a refused Init: settles its claim by `refusal`.
fn settle_refused(
    home: &Path,
    store: &str,
    name: &str,
    refusal: &SdkRefusal,
    local: bool,
) -> Result<()> {
    let record = ProjectRecord::read(home, store, name)?;
    let op = record.and_then(|record| record.op());
    let Some(op) = op.filter(|op| op.name() == INIT && op.mine()) else {
        return Ok(());
    };
    if (op.phase() == "send" && refusal.code == "Unknown")
        || (op.phase() == "install"
            && refusal.code == "Unavailable"
            && op.args().get_text("copy").is_some())
    {
        if let (Some(machine), Some(copy)) =
            (op.args().get_text("machine"), op.args().get_text("copy"))
        {
            record_staged(home, (store, name), &op, machine, copy)?;
        }
        return abandon(home, store, name);
    }
    let installing = op.phase() == "install";
    let unknown = match refusal.code.as_str() {
        "Unknown" | "Stopped" => true,
        "Failed" => local,
        _ => false,
    };
    let log = local && refusal.code != "Stopped";
    match installing && unknown {
        true => uncertain(home, store, name, &refusal.message, log),
        false => abandon(home, store, name),
    }
}

/// Records the Init `op`'s copy `copy` on `machine` as an `init_staged`
/// leftover of Store `store`. When it cannot be recorded the entry is kept
/// with its `op` uncertain and no longer this process's (so no abandon
/// removes it and the next call settles it) and the failure is answered.
pub(crate) fn record_staged(
    home: &Path,
    (store, name): (&str, &str),
    op: &Op,
    machine: &str,
    copy: &str,
) -> Result<()> {
    let now = layerfs_home::disk::now_ms();
    let Err(refusal) = crate::admin::record::settle::record_init_staged(
        home,
        store,
        machine,
        op.id(),
        now,
        name,
        copy,
    ) else {
        return Ok(());
    };
    uncertain(home, store, name, &refusal.message, false)?;
    Err(refusal)
}
