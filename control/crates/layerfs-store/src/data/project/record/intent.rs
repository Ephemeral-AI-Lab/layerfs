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
//! with its owner released. A delete records its `op` on the record
//! it deletes: success removes the entry with it, a certain failure drops
//! the `op`, an uncertain one keeps it marked uncertain.
use crate::data::project::delete::run::Intent;
use crate::data::project::init::sqlite::make_entry;
use crate::data::project::record::project::ProjectRecord;
use layerfs_history::LayerStackId;
use layerfs_home::disk::paths;
use layerfs_home::lock::home;
use layerfs_home::record::intent::{Op, FIELD};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// The operation name an Init records.
pub const INIT: &str = "project.init";
/// The operation name a delete records.
pub const DELETE: &str = "project.delete";

/// The record of project `name` of Store `store` with `op` set.
fn holding(record: ProjectRecord, op: &Op) -> ProjectRecord {
    let mut fields = op.to_record().clone();
    // An abandoned Init always needs settlement. Delete needs an explicit
    // flag only for a lost answer. Older readers already default to false
    // and treat missing arguments as null.
    if let SdkValue::Map(map) = &mut fields {
        map.retain(|(key, value)| match key.as_str() {
            "uncertain" => op.name() != INIT && op.uncertain(),
            "args" if op.name() == DELETE => !matches!(value, SdkValue::Null),
            _ => true,
        });
    }
    record.with(FIELD, fields)
}

/// Claims project `name` of Store `store` for an Init of this process:
/// under the home's lock its entry folder is made and its record written
/// holding the Init's `op` at `phase`. An entry already there is
/// `NameTaken` with its `home` source.
pub fn claim(home: &Path, store: &str, name: &str, phase: &str) -> Result<()> {
    claim_with(home, store, name, phase, SdkValue::Null).map(drop)
}

/// [`claim`] recording initial `args` (such as source `folder`) on the Init's `op`.
pub fn claim_with(home: &Path, store: &str, name: &str, phase: &str, args: SdkValue) -> Result<Op> {
    let _lock = home::take(home)?;
    make_entry(home, store, name)?;
    let op = Op::begin(INIT, phase, args)?;
    let fields = SdkValue::map([("name", SdkValue::text(name))]);
    let record = ProjectRecord::from_record(store, name, fields);
    holding(record, &op).write(home)?;
    Ok(op)
}

/// A delete starts from one home claim or one orphaned receipt, never both.
pub enum Pin {
    Claimed(Claim),
    Retry(Intent),
}

impl Pin {
    pub fn claim(&self) -> Option<&Claim> {
        match self {
            Self::Claimed(owner) => Some(owner),
            Self::Retry(_) => None,
        }
    }
}

/// Identity of one delete and the interrupted operation it superseded.
pub struct Claim {
    pub prior: Option<Op>,
    pub(crate) stack: Option<LayerStackId>,
    op: Op,
}

/// Begins operation `call` (a delete) at `phase` on the record of project
/// `name` of Store `store`, when there is one: refused `Busy` while
/// a live operation holds it, even in this process. A dead owner is
/// replaced. Pin the new operation ID or any retry receipt under this lock.
pub fn begin(home: &Path, store: &str, name: &str, call: &str, phase: &str) -> Result<Option<Pin>> {
    let _lock = home::take(home)?;
    let Some(record) = ProjectRecord::read(home, store, name)? else {
        return Ok(Intent::read(home, store, name)?.map(Pin::Retry));
    };
    // Carry the original Init fields verbatim, including legacy flags.
    let held = Op::of(record.to_record());
    if let Some(op) = &held {
        op.blocks_while_running("project", &format!("{store}/{name}"))?;
    }
    // A refused delete must leave an interrupted Init recoverable. Carry
    // its one claim through a crash during the lookup, never a chain of
    // delete claims. Only a receipt can authorize retrying admission.
    let prior = held.as_ref().and_then(|op| match op.name() {
        INIT => Some(op.clone()),
        DELETE => Op::decode(op.args().get("init")?).filter(|saved| saved.name() == INIT),
        _ => None,
    });
    let args = match &prior {
        Some(init) => SdkValue::map([("init", init.to_record().clone())]),
        None => SdkValue::Null,
    };
    let op = Op::begin(call, phase, args)?;
    let stack = record.stack_id();
    holding(record, &op).write(home)?;
    if let Some(old) = held.filter(|op| op.name() == DELETE) {
        Op::clear_ended_in_process(old.id());
    }
    Ok(Some(Pin::Claimed(Claim { prior, stack, op })))
}

/// Pin the proposed Stack in the existing identity field before dispatch.
pub fn install(
    home: &Path,
    store: &str,
    name: &str,
    claim: &Op,
    stack: Option<LayerStackId>,
) -> Result<ProjectRecord> {
    let _lock = home::take(home)?;
    let changed = || layerfs_home::reply::outcome::refused("Conflict", "Init claim changed");
    let record = ProjectRecord::read(home, store, name)?.ok_or_else(changed)?;
    let op = record
        .op()
        .filter(|op| op.id() == claim.id() && op.name() == INIT && op.mine())
        .ok_or_else(changed)?;
    let record = match stack {
        Some(id) => record.with(
            "stack",
            SdkValue::text(layerfs_protocol::sdk::hex(id.as_slice())),
        ),
        None => record,
    };
    let record = holding(record, &op.at("install"));
    record.write(home)?;
    Ok(record)
}

/// Once the Store committed, a publication failure must leave the claim
/// recoverable. In particular, a lock timeout is not a failed worker send.
pub fn publish(
    home: &Path,
    store: &str,
    name: &str,
    expected: &ProjectRecord,
    project: ProjectRecord,
) -> Result<()> {
    let write = || {
        let _lock = home::take(home)?;
        let current = ProjectRecord::read(home, store, name)?;
        if current.as_ref().map(ProjectRecord::to_record) != Some(expected.to_record()) {
            return Err(layerfs_home::reply::outcome::refused(
                "Conflict",
                "Init claim changed after install",
            ));
        }
        crate::admin::stage::stage!("project.init", "Publishing", false);
        project.write(home)
    };
    write().map_err(|mut error| {
        error.code = "Unknown".to_owned();
        crate::data::unknown::named_unknown(error, "project", name, None)
    })
}

/// Only the original claim can authorize sending its staging copy.
pub fn stage(home: &Path, store: &str, name: &str, claim: &Op, args: SdkValue) -> Result<()> {
    let _lock = home::take(home)?;
    if let Some(record) = ProjectRecord::read(home, store, name)? {
        if claim.name() == INIT && claim.mine() && record.op().as_ref() == Some(claim) {
            return holding(record, &claim.clone().at("send").with_args(args)).write(home);
        }
    }
    Err(layerfs_home::reply::outcome::refused(
        "Conflict",
        "Init claim changed before send",
    ))
}

/// A delayed delete must never alter a replacement, even another delete
/// from the same process. Compare the claim and act under one home lock.
impl Claim {
    pub(crate) fn owned_op(&self, record: &ProjectRecord) -> Option<Op> {
        if record.stack_id() != self.stack {
            return None;
        }
        record
            .op()
            .filter(|op| op.name() == DELETE && op.id() == self.op.id() && op.mine())
    }

    fn current(&self, home: &Path, store: &str, name: &str) -> Result<(ProjectRecord, Op)> {
        if let Some(record) = ProjectRecord::read(home, store, name)? {
            if let Some(op) = self.owned_op(&record) {
                return Ok((record, op));
            }
        }
        Err(layerfs_home::reply::outcome::refused(
            "Conflict",
            "delete claim changed",
        ))
    }

    pub fn remove(&self, home: &Path, store: &str, name: &str) -> Result<()> {
        let _lock = home::take(home)?;
        self.current(home, store, name)?;
        remove_entry(home, store, name)
    }

    pub fn finish(
        &self,
        home: &Path,
        store: &str,
        name: &str,
        unknown: Option<&str>,
    ) -> Result<()> {
        self.settle(home, store, name, unknown)
            .inspect_err(|error| {
                // A failed home write cannot keep this process Busy with itself.
                // A replacement already owns a different operation.
                if error.code != "Conflict" {
                    self.op.end_in_process();
                }
            })
    }

    fn settle(&self, home: &Path, store: &str, name: &str, unknown: Option<&str>) -> Result<()> {
        let _lock = home::take(home)?;
        let (record, op) = self.current(home, store, name)?;
        if let Some(init) = &self.prior {
            if Intent::read(home, store, name)?.is_none() {
                return record.with(FIELD, init.to_record().clone()).write(home);
            }
        }
        match unknown {
            Some(message) => {
                let op = op.as_uncertain().unowned();
                op.log_uncertain(home, "project", &format!("{store}/{name}"), message);
                holding(record, &op).write(home)
            }
            None => record.without(FIELD).write(home),
        }
    }
}

/// Release only our Init after a failed settlement. The Init may have
/// logged its lost reply already. Keep its exact copy and Stack identity.
fn release_init(home: &Path, store: &str, name: &str, id: &str) -> Result<()> {
    let _lock = home::take(home)?;
    let Some(record) = ProjectRecord::read(home, store, name)? else {
        return Ok(());
    };
    match record.op() {
        Some(op) if op.name() == INIT && op.id() == id && op.mine() => {
            holding(record, &op.unowned()).write(home)
        }
        _ => Ok(()),
    }
}

/// Retire only this Init, even when another caller shares the same PID.
pub fn abandon(home: &Path, store: &str, name: &str, claim: &Op) -> Result<()> {
    let _lock = home::take(home)?;
    let held = ProjectRecord::read(home, store, name)?.and_then(|record| record.op());
    if held.is_some_and(|op| op.name() == INIT && op.id() == claim.id() && op.mine()) {
        remove_entry(home, store, name)?;
    }
    Ok(())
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
/// diagnosis on a failure it cannot classify): its owner is released,
/// and logged when `local` (a worker's Init logged its copy's
/// line). Any other refusal is certain and removes the entry. A copy sent
/// to a machine is recorded `init_staged` first; when that record cannot
/// be written the entry is kept (its `op` uncertain, for the next call to
/// settle). Answers the Init's own `outcome`: a settle that fails never
/// replaces it, so an `Unknown` stays `Unknown`; the failure is answered
/// beside it (S4), in the message and as `detail.settle { code, message }`.
/// A refusal that already carries `detail.settle` (a worker Init stopped
/// before its request, whose copy could not be discarded or recorded or
/// whose entry could not be removed, `init/run.rs` `stopped_with`) is
/// answered as it is and its entry left as that failure left it: settling
/// it again could remove the entry of a copy nothing records. Its `op` is
/// released here ([`release_init`]), so
/// another process's call settles it while this one goes on (a Node SDK or
/// MCP process); when even that cannot be written it stays this process's
/// until it ends, the next call settles it then, and the mark's failure is
/// answered beside the first (`; marking it uncertain failed too: …`;
/// #373 review 1).
pub fn settle_init<T>(
    home: &Path,
    store: &str,
    name: &str,
    claim: &Op,
    outcome: Result<T>,
    local: bool,
) -> Result<T> {
    let Err(refusal) = outcome else {
        return outcome;
    };
    if refusal.detail.get("settle").is_some() {
        return Err(match release_init(home, store, name, claim.id()) {
            Ok(()) => refusal,
            Err(failure) => crate::admin::record::intent::beside(
                refusal,
                crate::admin::record::intent::Beside::Mark,
                &failure,
            ),
        });
    }
    match settle_refused(home, store, name, claim, &refusal, local) {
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
    claim: &Op,
    refusal: &SdkRefusal,
    local: bool,
) -> Result<()> {
    let _lock = home::take(home)?;
    let Some(record) = ProjectRecord::read(home, store, name)? else {
        return Ok(());
    };
    let Some(op) = record
        .op()
        .filter(|op| op.name() == INIT && op.id() == claim.id() && op.mine())
    else {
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
        return remove_entry(home, store, name);
    }
    let installing = op.phase() == "install";
    let unknown = match refusal.code.as_str() {
        "Unknown" | "Stopped" => true,
        "Failed" => local,
        _ => false,
    };
    if !installing || !unknown {
        return remove_entry(home, store, name);
    }
    if local && refusal.code != "Stopped" {
        op.log_uncertain(
            home,
            "project",
            &format!("{store}/{name}"),
            &refusal.message,
        );
    }
    holding(record, &op.unowned()).write(home)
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
    release_init(home, store, name, op.id())?;
    Err(refusal)
}
