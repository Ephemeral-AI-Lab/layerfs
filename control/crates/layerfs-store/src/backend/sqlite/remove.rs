//! `store.remove`: a sqlite Store deleted wherever it is, with its projects.
use crate::admin::record::store::{self, StoreRef};
use crate::admin::route::executor::{self, Executor};
use crate::admin::stage::stage;
use crate::admin::{host_worker::handoff, record::intent};
use crate::backend::sqlite::family::{advance, begin_maintenance, ended, settle, step};
use crate::backend::sqlite::step_request::{StepFrame, StoreStep};
use crate::Related;
use layerfs_home::disk::paths;
use layerfs_home::lock::entity::{self, EntityLock};
use layerfs_home::record::intent::{Op, Standing};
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
/// removal before either lock. The ended restore folders the record names are
/// swept first, before anything is deleted or sent (F6); only this Store's
/// own folders that stay hold the remove (N3; one naming no Store holds
/// none, #373 review item 6). Once anything is deleted, a refusal names it
/// (`detail.deleted`, B1): a later delete's refusal after a leftover copy
/// went (#373 review F4), and every refusal of the last step, the host's
/// copy among them once it went with the Store's folder (item 5).
pub fn remove(home: &Path, name: &str, related: Related) -> Outcome {
    handoff::recover(home, name, intent::REMOVE, None)?;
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
    let staging = restore_staging(&record);
    stage!(when staging, "store.remove", "BeforeSweep", false);
    sweep_restores(home, name, staging)?;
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
    // the copies an ended move or remove left on other machines, if the
    // record names any: they go too, and `op.args.leftover` (and `leftovers`
    // when multiple) records them, so settling an interrupted remove makes
    // them `store_copy` leftovers the next `store.remove` deletes
    let mut want_left = std::collections::BTreeSet::new();
    for left in crate::backend::sqlite::move_leftover::leftover(&record) {
        if left.on != machine {
            want_left.insert(left.on);
        }
    }
    let mut leftover_executors = Vec::new();
    for on in &want_left {
        let mut ex = executor::on_machine(home, on)?;
        if let Executor::Worker(worker) = &mut ex {
            worker.ready()?;
        }
        leftover_executors.push(ex);
    }
    let mut fields = vec![("machine", SdkValue::text(&machine))];
    if let Some(first) = want_left.iter().next() {
        fields.push(("leftover", SdkValue::text(first)));
    }
    if want_left.len() > 1 {
        let list = want_left.iter().map(SdkValue::text).collect();
        fields.push(("leftovers", SdkValue::List(list)));
    }
    let args = layerfs_home::reply::values::map_of(fields);
    // what a remove that goes on deletes before the Store's folder: the
    // copies on workers, and the Store's file when a worker holds it
    let mut deleted: Vec<String> = want_left
        .iter()
        .zip(&leftover_executors)
        .filter(|(_, ex)| matches!(ex, Executor::Worker(_)))
        .map(|(on, _)| on.clone())
        .collect();
    if matches!(executor, Executor::Worker(_)) {
        deleted.push(machine.clone());
    }
    let steps = steps_lock(home, name)?;
    let mut op = Op::begin(intent::REMOVE, "check", args)?;
    let worker = handoff::observe(home, &record);
    let expected = record.binding();
    let copies = |record: &store::StoreRecord| {
        use crate::admin::record::settle::Kind;
        crate::admin::record::leftovers::pending_cleanups(record)
            .into_iter()
            .filter(|item| matches!(item.kind, Kind::Partial | Kind::StoreCopy))
            .collect::<Vec<_>>()
    };
    let pending = copies(&record);
    let (previous, worker) = begin_maintenance(home, name, &op, related, worker, |record| {
        if record.machine()? != machine || record.binding() != expected || copies(record) != pending
        {
            return Err(refused(
                "Conflict",
                format!("Store {name} moved off {machine} meanwhile; nothing was removed"),
            ));
        }
        let now_left: std::collections::BTreeSet<String> =
            crate::backend::sqlite::move_leftover::leftover(record)
                .into_iter()
                .filter(|left| left.on != machine)
                .map(|left| left.on)
                .collect();
        if now_left != want_left {
            return Err(refused(
                "Conflict",
                format!("Store {name} changed meanwhile; nothing was removed"),
            ));
        }
        let previous = record.op();
        if previous.as_ref().map(Op::standing) == Some(Standing::Running) {
            record.unheld()?;
        }
        // `settle::touch` above settled any dead `op`; one whose owner died
        // since, uncertain, is replaced by this remove and put back by
        // `ended` if the remove fails with a known outcome
        Ok(previous.filter(|held| held.standing() == Standing::Unresolved))
    })?;
    handoff::finish(
        home,
        name,
        &op,
        worker.as_ref(),
        Some(related),
        previous.as_ref(),
    )?;
    // a machine whose Stores open in this process keeps the file under the
    // home: it goes with the Store's directory below
    let mut phase = "check";
    // the leftover copies deleted so far, which a later refusal names
    let mut gone: Vec<String> = Vec::new();
    let local_file = paths::store_file(home, name);
    let mut local_proof = None;
    let removed = settle(home, name, related, &op).and_then(|lease| {
        drop(lease);
        // a crash from here on leaves the file's fate unknown
        phase = "remove";
        let unknown = op.clone().as_uncertain();
        op = unknown;
        advance(home, name, &mut op, phase)?;
        if super::copy::exists(&local_file)? {
            local_proof = Some(super::copy::fingerprint(&local_file, op.id(), "copy")?);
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
        for (on, ex) in want_left.iter().zip(&mut leftover_executors) {
            let original = pending
                .iter()
                .find(|p| p.on == *on)
                .and_then(|p| p.by.as_deref())
                .ok_or_else(|| refused("Conflict", "missing leftover identity"))?;
            if let Executor::Worker(_) = ex {
                step(
                    home,
                    ex,
                    &StepFrame::on(name, StoreStep::Remove).placement(original),
                )?;
                gone.push(on.clone());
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
                if !leftover_executors
                    .iter()
                    .any(|ex| matches!(ex, Executor::Local))
                {
                    super::copy::absent(&paths::store_file(home, name))?;
                }
                step(
                    home,
                    &mut executor,
                    &StepFrame::on(name, StoreStep::Remove).placement(op.id()),
                )
            }
        }
    });
    if let Err(refusal) = removed {
        let uncertain = refusal.code == "Unknown";
        let ended = ended(
            home,
            name,
            &op,
            phase,
            &refusal,
            uncertain,
            previous.as_ref(),
        );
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
            let local = want_left
                .iter()
                .zip(&leftover_executors)
                .filter(|(_, ex)| matches!(ex, Executor::Local))
                .map(|(on, _)| on);
            let local = std::iter::once(&machine)
                .filter(|_| matches!(executor, Executor::Local))
                .chain(local);
            deleted.extend(local.cloned());
        }
        let refusal = unfinished(name, cause, &deleted, &stays);
        let ended = ended(home, name, &op, phase, &refusal, true, previous.as_ref());
        return Err(intent::with_settle(refusal, ended));
    }
    Ok(answer(name, Vec::new()))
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
/// and Store locks, F6's sweep again when the record names a restore
/// folder (so one recorded since the first sweep goes too), then the
/// Store's folder, its records and their `restore_staging` entry with it.
/// A refusal comes with what it leaves, for [`unfinished`].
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
        .and_then(|r| r.op())
        .is_none_or(|held| held.id() != op.id())
    {
        return Err(records(refused(
            "Conflict",
            "Store removal ownership changed",
        )));
    }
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
    if now.is_some_and(|r| restore_staging(&r)) {
        let left = crate::backup::jobs::staging::sweep_of(&home.join("store"), name);
        if left > 0 {
            let cause = refused("Failed", folders_left(name, left));
            return Err((cause, SWEEPS_AGAIN.to_owned()));
        }
    }
    remove_store_dir(home, name, steps)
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

/// Whether a record names a `restore_staging` leftover.
fn restore_staging(record: &store::StoreRecord) -> bool {
    crate::admin::record::settle::leftovers(record)
        .iter()
        .any(|l| l.kind == crate::admin::record::settle::Kind::RestoreStaging)
}

/// Sweeps the home's ended restore folders when Store `name`'s record names
/// one, before the remove deletes or sends anything. Under the home lock,
/// as every sweeper: a restore makes its folder and the folder's lock file
/// under it and takes that lock only after, so no folder is swept between
/// the two. The lock is released before the remove waits for its step lock
/// (C3). A folder of this Store's it could not remove (the home's
/// `log/sweep.jsonl` says why) refuses `Failed` with nothing changed, so
/// the records that name it stay (F6); another Store's folder, or one
/// naming none, does not hold this remove (N3, #373 review item 6).
fn sweep_restores(home: &Path, name: &str, staging: bool) -> Result<(), SdkRefusal> {
    if !staging {
        return Ok(());
    }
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

/// Deletes Store `name`'s folder, its Store file first (so a folder that
/// cannot go has deleted the file, whose machine the answer names), its
/// record last (so the next remove still finds the Store), then its step
/// lock; a refusal comes with what it leaves.
fn remove_store_dir(
    home: &Path,
    name: &str,
    steps: Option<(PathBuf, EntityLock)>,
) -> Result<(), (SdkRefusal, String)> {
    let dir = paths::store_dir(home, name);
    let file = paths::store_file(home, name);
    let stays = || format!("what is left of {} stays", dir.display());
    match std::fs::remove_file(&file) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Err((failed(format!("{}: {error}", file.display())), stays()));
        }
        _ => {}
    }
    empty_record_last(&dir, &paths::store_record(home, name))
        .map_err(|error| (failed(format!("{}: {error}", dir.display())), stays()))?;
    if let Some((path, lock)) = steps {
        let stays = format!("its step lock {} stays", path.display());
        lock.remove(&path).map_err(|refusal| (refusal, stays))?;
    }
    layerfs_home::record::generation::moved(home);
    Ok(())
}

/// Deletes Store folder `dir`: every entry but its `record` first, then
/// the record, then the folder. `remove_dir_all` deletes in listing order
/// and stops at the first error, so a subfolder that cannot go could leave
/// the folder without its record, and the next remove could not find the
/// Store to finish.
pub(super) fn empty_record_last(dir: &Path, record: &Path) -> std::io::Result<()> {
    if !std::fs::symlink_metadata(dir)?.is_dir() {
        return Err(std::io::Error::other("expected Store directory"));
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.path() == record {
            continue;
        }
        match entry.file_type()?.is_dir() {
            true => std::fs::remove_dir_all(entry.path())?,
            false => std::fs::remove_file(entry.path())?,
        }
    }
    match std::fs::remove_file(record) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    std::fs::remove_dir(dir)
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
    if now.op().as_ref().map(Op::standing) == Some(Standing::Running) {
        now.unheld()?;
    }
    (related.store_idle)(home, name)?;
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
    if restore_staging(&now) {
        let left = crate::backup::jobs::staging::sweep_of(&home.join("store"), name);
        if left > 0 {
            let cause = refused("Failed", folders_left(name, left));
            return Err(unfinished(name, cause, &[], SWEEPS_AGAIN));
        }
    }
    let file = paths::store_file(home, name);
    let copies = crate::admin::record::settle::leftovers(&now);
    let mut local = copies.iter().filter(|item| {
        item.kind == crate::admin::record::settle::Kind::StoreCopy && here.contains(&item.on)
    });
    match (local.next(), local.next(), &steps) {
        (Some(copy), None, Some((_, lock))) if !copy.by.is_empty() => {
            super::copy::check_delete(&file, lock, &copy.by)?;
        }
        _ => super::copy::absent(&file)?,
    }
    let had = has_file(home, name);
    remove_store_dir(home, name, steps).map_err(|(cause, stays)| {
        let deleted = match had && !has_file(home, name) {
            true => here.as_slice(),
            false => &[],
        };
        unfinished(name, cause, deleted, &stays)
    })?;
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
