//! `store.remove`: a sqlite Store deleted wherever it is, with its projects.
use crate::admin::open::lease;
use crate::admin::record::leftovers::{pending_cleanups, Pending};
use crate::admin::record::settle::Kind;
use crate::admin::record::store::{self, StoreRef};
use crate::admin::route::executor::{self, Executor};
use crate::admin::stage::stage;
use crate::admin::{host_worker::handoff, record::intent};
use crate::backend::drain;
use crate::backend::sqlite::family::{begin_maintenance, ended, settle, step};
use crate::backend::sqlite::step_request::{StepFrame, StoreStep};
use crate::Related;
use layerfs_home::disk::paths;
use layerfs_home::lock::entity::{self, EntityLock};
use layerfs_home::record::intent::Op;
use layerfs_home::reply::outcome::{failed, refused, Outcome};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::{Path, PathBuf};

/// `store.remove`: deletes a sqlite Store wherever it is, with every project
/// in it. Its backups stay in their buckets. A stopped machine is started
/// before the locks are taken, never under them. A gone process's `op` is
/// settled first by the settle core (a dead remove's undeleted copies become
/// `store_copy` leftovers, deleted here before the record goes); a live
/// one's is `Busy`. A Store whose record this
/// build does not read, or on a machine whose record has no 2.0 name, goes
/// by its records alone, and `left` says what may remain. The Store's step
/// lock is taken before its operation is recorded and before the home and
/// Store locks it holds for that operation. A contended step refuses
/// removal before either lock. Sweep ended restore folders by their own
/// Store names before deleting or sending anything (F6). Only this Store's
/// own folders that stay hold the remove (N3; one naming no Store holds
/// none, #373 review item 6). Once anything is deleted, a refusal names it
/// (`detail.deleted`, B1): a later delete's refusal after a leftover copy
/// went (#373 review F4), and every refusal of the last step, the host's
/// copy among them once it went with the Store's folder (item 5).
pub fn remove(home: &Path, name: &str, related: Related) -> Outcome {
    let record = crate::admin::record::settle::touch(home, name, None)?;
    let Ok(store_ref) = record.store_ref() else {
        let left = store::forget_unread(home, name, related)?;
        return Ok(answer(name, left));
    };
    if let StoreRef::Postgres { .. } = store_ref {
        return Err(refused(
            "InvalidInput",
            format!("Store {name} is a PostgreSQL database; `layerfs store disconnect {name}` forgets it and keeps its data"),
        ));
    }
    stage!("store.remove", "BeforeSweep", false);
    sweep_restores(home, name)?;
    let machine = store_ref.machine()?.to_owned();
    if nameless(home, &machine)? {
        let left = forget_on_nameless(home, name, &machine, related)?;
        return Ok(answer(name, left));
    }
    let mut executor = executor::plan(home, store_ref)?;
    if let Executor::Worker(worker) = &mut executor {
        worker.ready()?;
    }
    crate::admin::record::settle::clean_init_staged(home, name, None)?;
    crate::data::project::export::sweep_dead_staging(home, name, record.binding());
    // Admission requires a settled record. Derive destinations and their
    // original owner IDs from the same set that admission rechecks.
    record.require_settled()?;
    let copies = |record: &store::StoreRecord| {
        pending_cleanups(record)
            .into_iter()
            .filter(|item| matches!(item.kind, Kind::Partial | Kind::StoreCopy))
            .collect::<Vec<_>>()
    };
    let pending = copies(&record);
    let destinations = pending
        .iter()
        .map(|item| item.on.as_str())
        .filter(|on| *on != machine)
        .collect::<std::collections::BTreeSet<_>>();
    let mut leftovers = Vec::with_capacity(destinations.len());
    for on in destinations {
        let owner = copy_owner(name, on, &pending)?;
        let mut ex = executor::on_machine(home, on)?;
        if let Executor::Worker(worker) = &mut ex {
            worker.ready()?;
        }
        leftovers.push((on, owner, ex));
    }
    let steps = steps_lock(home, name)?;
    let args = SdkValue::map([("machine", SdkValue::text(&machine))]);
    // No new copies are created. An interrupted remove always retries
    // against the original copy list, even if no delete has started.
    let op = Op::begin(intent::REMOVE, "remove", args)?.as_uncertain();
    let worker = handoff::observe(home, &record);
    let expected = record.binding();
    let ((), worker) = begin_maintenance(home, name, &op, related, worker, |record| {
        if record.machine()? != machine || record.binding() != expected || copies(record) != pending
        {
            return Err(refused(
                "Conflict",
                format!("Store {name} moved off {machine} meanwhile; nothing was removed"),
            ));
        }
        Ok(())
    })?;
    handoff::finish_stoppable(home, name, &op, worker.as_ref(), Some(related), None)?;
    // a machine whose Stores open in this process keeps the file under the
    // home: it goes with the Store's directory below
    let mut phase = "check";
    // the leftover copies deleted so far, which a later refusal names
    let mut gone: Vec<String> = Vec::new();
    let local_file = paths::store_file(home, name);
    let mut local_proof = None;
    let mut displaced = false;
    // Keep the external guard through the final local unlink.
    let users = settle(home, name, related, &op);
    let removed = users.as_ref().map_err(Clone::clone).and_then(|_| {
        stage!("store.remove", "BeforeDelete", false);
        phase = "remove";
        {
            let _store = store::lock(home, name)?;
            let now = store::StoreRecord::of(home, name)?;
            if now.field(layerfs_home::record::intent::FIELD) != Some(op.to_record())
                || now.binding() != expected
                || now.machine()? != machine
                || copies(&now) != pending
            {
                displaced = true;
                return Err(refused("Conflict", "Store changed before removal"));
            }
        }
        if super::copy::exists(&local_file)? {
            let proof = |state| super::copy::fingerprint(&local_file, op.id(), state);
            if matches!(executor, Executor::Local) {
                // Reading the catalog can touch shared memory. Keep the database
                // stable across the read, then bind the resulting sidecars.
                let before = proof("snapshot")?;
                let binding =
                    expected.ok_or_else(|| refused("Conflict", "missing Store binding"))?;
                super::copy::verify_binding(&local_file, binding)?;
                local_proof = Some(proof("copy")?);
                if before != proof("snapshot")? {
                    return Err(refused("Conflict", "Store changed during removal"));
                }
            } else {
                local_proof = Some(proof("copy")?);
            }
        } else if super::copy::exists(&super::step_run::with_suffix(&local_file, ".incoming"))? {
            local_proof = Some(super::copy::fingerprint(&local_file, op.id(), "verified")?);
        }
        if matches!(executor, Executor::Worker(_)) {
            let prepare = StepFrame {
                store: name.to_owned(),
                store_record: Some(record.to_record().clone()),
                step: StoreStep::PrepareRemove,
            }
            .placement(op.id());
            step(home, &mut executor, &prepare)?;
        }
        for (on, original, ex) in &mut leftovers {
            if let Executor::Worker(_) = ex {
                step(
                    home,
                    ex,
                    &StepFrame::on(name, StoreStep::Remove).placement(original),
                )?;
                gone.push((*on).to_owned());
            } else {
                let lock = &steps
                    .as_ref()
                    .ok_or_else(|| refused("Conflict", "missing leftover lock"))?
                    .1;
                super::copy::check_delete(&paths::store_file(home, name), lock, original)?;
            }
        }
        match executor {
            Executor::Local => Ok(SdkValue::Null),
            Executor::Worker(_) => {
                if !leftovers
                    .iter()
                    .any(|(_, _, ex)| matches!(ex, Executor::Local))
                {
                    super::copy::absent(&paths::store_file(home, name))?;
                }
                let answer = step(
                    home,
                    &mut executor,
                    &StepFrame::on(name, StoreStep::Remove).placement(op.id()),
                )?;
                gone.push(machine.clone());
                Ok(answer)
            }
        }
    });
    if let Err(refusal) = removed {
        if displaced {
            return Err(refusal);
        }
        let uncertain = refusal.code == "Unknown";
        let ended = ended(home, name, &op, phase, &refusal, uncertain);
        // once a copy is gone, the answer says so (S2, #373 review F4)
        let refusal = match gone.is_empty() {
            true => refusal,
            false => unfinished(name, refusal, &gone, RECORDS_STAY),
        };
        return Err(intent::with_settle(refusal, ended));
    }
    // from here on a refusal names what the remove already deleted (S2,
    // B1): the copies and file on workers, and once this step deleted the
    // Store file in the home (the Store's folder deletes it first), the
    // machine whose calls run in this process: the Store's own, or the one
    // an earlier move left a copy on (#373 review item 5)
    let had = has_file(home, name);
    if let Err((cause, stays)) = finish(home, name, steps, &op, local_proof) {
        if had && !has_file(home, name) {
            if matches!(executor, Executor::Local) {
                gone.push(machine);
            }
            for (on, _, ex) in leftovers {
                if matches!(ex, Executor::Local) {
                    gone.push(on.to_owned());
                }
            }
        }
        let refusal = unfinished(name, cause, &gone, &stays);
        let ended = ended(home, name, &op, phase, &refusal, true);
        return Err(intent::with_settle(refusal, ended));
    }
    Ok(answer(name, Vec::new()))
}

/// An installed copy takes precedence over an earlier partial on the
/// same machine. Only the step lock can confirm the chosen operation ID.
fn copy_owner<'a>(name: &str, on: &str, pending: &'a [Pending]) -> Result<&'a str, SdkRefusal> {
    for kind in [Kind::StoreCopy, Kind::Partial] {
        let mut copies = pending.iter().filter(|p| p.on == on && p.kind == kind);
        let Some(copy) = copies.next() else { continue };
        let Some(id) = copy.by.as_deref() else { break };
        let Some(next) = copies.next() else {
            return Ok(id);
        };
        if next.by.is_none() || copies.any(|other| other.by.is_none()) {
            break;
        }
        return Err(refused(
            "Conflict",
            format!(
                "Store {name} has ambiguous copy identity on machine {on}. \
                 Run `layerfs store compact {name}` to clean proven copies before retrying removal"
            ),
        ));
    }
    Err(refused(
        "Conflict",
        format!(
            "Store {name} cannot remove the copy on machine {on} without its original operation ID"
        ),
    ))
}

/// Whether Store `name`'s file in the home is there (anything at its path,
/// read without following a link), so a step that finds it gone after
/// finding it there deleted it.
fn has_file(home: &Path, name: &str) -> bool {
    std::fs::symlink_metadata(paths::store_file(home, name)).is_ok()
}

/// What a refusal of [`finish`] before the Store's folder leaves.
const RECORDS_STAY: &str = "its records stay, and the next `store remove` finishes";
/// What a restore folder left at [`finish`] leaves (F6).
const SWEEPS_AGAIN: &str =
    "its records stay, and the next `store remove` sweeps again and finishes";

/// The remove's last step, after its deletes on workers: under the home
/// and Store locks, sweep again for any restore interrupted since admission,
/// then verify the local proof and delete the Store's folder under one Store
/// X. A refusal comes with what it leaves, for [`unfinished`].
fn finish(
    home: &Path,
    name: &str,
    steps: Option<(PathBuf, EntityLock)>,
    op: &Op,
    local_proof: Option<[u8; 32]>,
) -> Result<(), (SdkRefusal, String)> {
    let records = |refusal| (refusal, RECORDS_STAY.to_owned());
    let _lock = layerfs_home::lock::home::take(home).map_err(records)?;
    let _store = store::lock(home, name).map_err(records)?;
    let now = store::StoreRecord::read(home, name).map_err(records)?;
    if now
        .as_ref()
        .and_then(|r| r.field(layerfs_home::record::intent::FIELD))
        != Some(op.to_record())
    {
        return Err(records(refused(
            "Conflict",
            "Store removal ownership changed",
        )));
    }
    let left = crate::backup::jobs::staging::sweep_of(&home.join("store"), name);
    if left > 0 {
        let cause = refused("Failed", folders_left(name, left));
        return Err((cause, SWEEPS_AGAIN.to_owned()));
    }
    let check = |_: Option<&EntityLock>| {
        let file = paths::store_file(home, name);
        if let Some(proof) = local_proof {
            let state = if super::copy::exists(&file).map_err(records)? {
                "copy"
            } else {
                "verified"
            };
            if super::copy::fingerprint(&file, op.id(), state).map_err(records)? != proof {
                return Err(records(refused(
                    "Conflict",
                    "the local Store changed during removal",
                )));
            }
        } else {
            super::copy::absent(&file).map_err(records)?;
        }
        Ok(())
    };
    remove_store_dir(home, name, steps, |cause, stays| (cause, stays), check)
}

/// Store `name`'s step lock (`store/.<name>.steps.lock`) when a step ever
/// made it, taken with no home or Store lock held, before the ones the
/// remove holds for its operation, and held until the Store's folder
/// is gone. Refuse a contended step immediately, before recording removal.
fn steps_lock(home: &Path, name: &str) -> Result<Option<(PathBuf, EntityLock)>, SdkRefusal> {
    let path = paths::store_steps_lock(home, name);
    match std::fs::symlink_metadata(&path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(failed(error)),
    }
    let held = format!(
        "another step of Store {name} held its step lock ({})",
        path.display()
    );
    match entity::take_current(&path, std::time::Duration::ZERO, &held) {
        Ok(lock) => Ok(Some((path, lock))),
        Err(refusal) if refusal.code == "Unavailable" => Err(refused(
            "Busy",
            format!("Store {name} is busy: {}", refusal.message),
        )),
        Err(refusal) => Err(refusal),
    }
}

/// Sweep this Store's ended restore folders before the remove deletes
/// or sends anything. Take the home lock first,
/// as every sweeper: a restore makes its folder and the folder's lock file
/// under it and takes that lock only after, so no folder is swept between
/// the two. The lock is released before the remove waits for its step lock
/// (C3). A folder of this Store's it could not remove (the home's
/// `log/sweep.jsonl` says why) refuses `Failed` with nothing changed, so
/// the Store stays (F6). Other Stores' folders stay untouched (N3).
fn sweep_restores(home: &Path, name: &str) -> Result<(), SdkRefusal> {
    let _lock = layerfs_home::lock::home::take(home)?;
    match crate::backup::jobs::staging::sweep_of(&home.join("store"), name) {
        0 => Ok(()),
        left => Err(refused(
            "Failed",
            format!(
                "Store {name} was not removed: {}; nothing was changed, and the next `store \
                 remove` sweeps again",
                folders_left(name, left)
            ),
        )),
    }
}

/// `left` ended restore folders of Store `name` that a sweep could not
/// remove (F6, N3).
fn folders_left(name: &str, left: usize) -> String {
    format!(
        "{left} folder(s) an ended restore of Store {name} left could not be removed (the \
         home's log/sweep.jsonl says why)"
    )
}

/// A remove that refused (`cause`) after deleting on the machines `deleted`
/// names: `Failed` (`Unknown` when the cause's outcome is unknown), saying
/// what it deleted (`detail.deleted`, S2) and what it leaves (`stays`),
/// with the cause's code, words ([`intent::cause_words`]: a lock's
/// expiry says nothing was changed, true of its own wait only) and any
/// detail of its own (`detail.cause {code, message, detail}`); never that
/// nothing was changed or that the Store was not removed (B1).
fn unfinished(name: &str, cause: SdkRefusal, deleted: &[String], stays: &str) -> SdkRefusal {
    let why = intent::cause_words(&cause.message);
    let head = match deleted {
        [] => format!("Store {name}'s remove did not finish"),
        _ => format!(
            "Store {name} was deleted on machine {}, but its remove did not finish",
            deleted.join(", ")
        ),
    };
    let code = match cause.code.as_str() {
        "Unknown" => "Unknown",
        _ => "Failed",
    };
    let mut refusal = refused(code, format!("{head}: {why}; {stays}"));
    let deleted = deleted.iter().map(SdkValue::text).collect();
    let mut about = vec![
        ("code", SdkValue::text(&cause.code)),
        ("message", SdkValue::text(why)),
    ];
    if !matches!(cause.detail, SdkValue::Null) {
        about.push(("detail", cause.detail.clone()));
    }
    let about = layerfs_home::reply::values::map_of(about);
    refusal.detail = SdkValue::map([("deleted", SdkValue::List(deleted)), ("cause", about)]);
    refusal
}

/// Deletes Store `name`'s folder on a real `dir` under one removal Store X,
/// running `check` (given borrowed `steps` lock) under that X before
/// unlinking. Drain/lock failures map via `fail`; `check` refusal is `E`.
fn remove_store_dir<E>(
    home: &Path,
    name: &str,
    steps: Option<(PathBuf, EntityLock)>,
    fail: impl Fn(SdkRefusal, String) -> E,
    check: impl for<'a> FnOnce(Option<&'a EntityLock>) -> Result<(), E>,
) -> Result<(), E> {
    let dir = paths::store_dir(home, name);
    let file = paths::store_file(home, name);
    let stays = || format!("what is left of {} stays", dir.display());
    let wrap_err = |cause: SdkRefusal| fail(cause, stays());
    let meta = match std::fs::symlink_metadata(&dir) {
        Ok(meta) => Some(meta),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(wrap_err(failed(format!("{}: {error}", dir.display())))),
    };
    let real_dir = meta.as_ref().is_some_and(|m| m.is_dir());
    let _store_x = real_dir
        .then(|| drain::removal_x_guard(&file).map_err(wrap_err))
        .transpose()?;
    check(steps.as_ref().map(|(_, lock)| lock))?;
    if real_dir {
        match std::fs::remove_file(&file) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(wrap_err(failed(format!("{}: {error}", file.display()))));
            }
            _ => {}
        }
    }
    if meta.is_some() {
        drain::empty_record_last(&dir, &paths::store_record(home, name))
            .map_err(|error| wrap_err(failed(format!("{}: {error}", dir.display()))))?;
    }
    if let Some((path, lock)) = steps {
        let stays = format!("its step lock {} stays", path.display());
        lock.remove(&path).map_err(|refusal| fail(refusal, stays))?;
    }
    layerfs_home::record::generation::moved(home);
    Ok(())
}

/// What a remove answers: `left` (each sentence about what may remain)
/// only when it took records alone.
fn answer(name: &str, left: Vec<String>) -> SdkValue {
    let mut fields = vec![
        ("outcome", SdkValue::text("removed")),
        ("store", SdkValue::text(name)),
    ];
    if !left.is_empty() {
        let left = left.into_iter().map(SdkValue::Text).collect();
        fields.push(("left", SdkValue::List(left)));
    }
    layerfs_home::reply::values::map_of(fields)
}

/// Whether machine `machine`'s record has no 2.0 name (RV3 FAIL 1), or a
/// live read found its VM gone (area 10): this build reaches nothing on
/// it, so a Store on it goes by its records alone.
fn nameless(home: &Path, machine: &str) -> Result<bool, layerfs_protocol::sdk::SdkRefusal> {
    let record = layerfs_machine::record::machine::MachineRecord::read(home, machine)?;
    Ok(record.is_some_and(|record| record.gone()))
}

/// Forgets sqlite Store `name` on machine `machine`, whose record has no
/// 2.0 name (RV3 FAIL 1): under the home lock and the Store's, once
/// nothing uses it ([`Related::store_idle`]) and no live operation holds
/// it, its folder in the home goes (its record, its projects' records and
/// leases). Nothing on the machine is reached or touched; the answer says
/// what may remain there, and on the machine an ended move left a copy on.
/// [`remove`] swept the restore folders first; the step lock comes before
/// the home and Store locks, as there.
fn forget_on_nameless(
    home: &Path,
    name: &str,
    machine: &str,
    related: Related,
) -> Result<Vec<String>, layerfs_protocol::sdk::SdkRefusal> {
    let steps = steps_lock(home, name)?;
    let _lock = layerfs_home::lock::home::take(home)?;
    let _store = store::lock(home, name)?;
    let now = store::StoreRecord::of(home, name)?;
    if now.machine().ok().as_deref() != Some(machine) || !nameless(home, machine)? {
        return Err(refused(
            "Conflict",
            format!("Store {name} changed meanwhile; nothing was removed"),
        ));
    }
    now.require_settled()?;
    (related.store_idle)(home, name)?;
    let _users = lease::exclude_locked(home, name)?;
    let leftovers: std::collections::BTreeSet<String> =
        crate::backend::sqlite::move_leftover::leftover(&now)
            .into_iter()
            .filter(|l| l.on != machine)
            .map(|l| l.on)
            .collect();
    // a copy an ended move left on the machine whose calls run in this
    // process is the Store file in the home: it goes with the Store's
    // folder, so it is named as deleted, never as untouched (S2, #373
    // review item 5)
    let mut here = Vec::new();
    let mut elsewhere = Vec::new();
    for on in leftovers {
        match layerfs_machine::runs_here(home, &on)? {
            true => here.push(on),
            false => elsewhere.push(on),
        }
    }
    let left = crate::backup::jobs::staging::sweep_of(&home.join("store"), name);
    if left > 0 {
        let cause = refused("Failed", folders_left(name, left));
        return Err(unfinished(name, cause, &[], SWEEPS_AGAIN));
    }
    let file = paths::store_file(home, name);
    let copies = crate::admin::record::settle::leftovers(&now);
    let mut local = copies.iter().filter(|item| {
        item.kind == crate::admin::record::settle::Kind::StoreCopy && here.contains(&item.on)
    });
    let by = match (local.next(), local.next()) {
        (Some(copy), None) if !copy.by.is_empty() => Some(copy.by.clone()),
        _ => None,
    };
    let had = has_file(home, name);
    let wrap = |cause: SdkRefusal, stays: String| {
        let gone_here = had && !has_file(home, name);
        let deleted = if gone_here { here.as_slice() } else { &[] };
        unfinished(name, cause, deleted, &stays)
    };
    let check = |held: Option<&EntityLock>| match (&by, held) {
        (Some(by), Some(lock)) => super::copy::check_delete(&file, lock, by),
        _ => super::copy::absent(&file),
    };
    remove_store_dir(home, name, steps, wrap, check)?;
    let on = layerfs_machine::record::machine::MachineRecord::read(home, machine)?;
    let mut left = vec![match on.is_some_and(|record| record.nameless()) {
        true => format!(
            "machine {machine}'s record has no 2.0 name, so only Store {name}'s records were \
             removed: its file stays on that machine's disk, in the VM or container an earlier \
             build made, which no call reaches"
        ),
        false => format!(
            "machine {machine}'s VM is gone, so only Store {name}'s records were removed: its \
             file was on that VM's disk, which its provider no longer holds"
        ),
    }];
    for on in elsewhere {
        left.push(format!(
            "the copy an ended move left on machine {on} was not touched either"
        ));
    }
    Ok(left)
}
