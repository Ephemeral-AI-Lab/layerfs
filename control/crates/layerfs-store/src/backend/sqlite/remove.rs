//! `store.remove`: a sqlite Store deleted wherever it is, with its projects.
use crate::admin::record::store::{self, StoreRef};
use crate::admin::route::executor::{self, Executor};
use crate::admin::stage::stage;
use crate::admin::{host_worker::handoff, record::intent};
use crate::backend::sqlite::family::{advance, begin_maintenance, ended, settle, step_on};
use crate::backend::sqlite::step_request::StoreStep;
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
/// Store locks it holds for that operation, so a wait for another call's
/// step holds neither (C3). The ended restore folders the record names are
/// swept first, before anything is deleted or sent (F6).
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
    let (previous, worker) = begin_maintenance(home, name, &op, related, worker, |record| {
        if record.machine()? != machine {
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
    let removed = settle(home, name, related, &op).and_then(|lease| {
        drop(lease);
        // a crash from here on leaves the file's fate unknown
        phase = "remove";
        let unknown = op.clone().as_uncertain();
        op = unknown;
        advance(home, name, &mut op, phase)?;
        for ex in &mut leftover_executors {
            if let Executor::Worker(_) = ex {
                step_on(home, ex, name, StoreStep::Remove)?;
            }
        }
        match executor {
            Executor::Local => Ok(SdkValue::Null),
            Executor::Worker(_) => step_on(home, &mut executor, name, StoreStep::Remove),
        }
    });
    if let Err(refusal) = removed {
        let uncertain = refusal.code == "Unknown";
        ended(
            home,
            name,
            &op,
            phase,
            &refusal,
            uncertain,
            previous.as_ref(),
        );
        return Err(refusal);
    }
    // F6: a restore folder recorded since the first sweep is swept under the
    // final locks; the Store's folder, its records and their
    // `restore_staging` entry with them, goes only once none is left, else
    // the remove stays unfinished for the next `store remove`, and its
    // answer says what it already deleted (S2)
    let removed = (|| {
        let _lock = layerfs_home::lock::home::take(home)?;
        let _store = store::lock(home, name)?;
        let now = store::StoreRecord::read(home, name)?;
        if now.is_some_and(|r| restore_staging(&r)) {
            let left = crate::backup::jobs::restore::sweep(&home.join("store"));
            if left > 0 {
                return Err(left_meanwhile(name, left, &deleted));
            }
        }
        remove_store_dir(home, name, steps)
    })();
    if let Err(refusal) = removed {
        ended(home, name, &op, phase, &refusal, true, previous.as_ref());
        return Err(refusal);
    }
    Ok(answer(name, Vec::new()))
}

/// Store `name`'s step lock (`store/.<name>.steps.lock`) when a step ever
/// made it, taken with no home or Store lock held, before the ones the
/// remove holds for its operation, and held until the Store's folder
/// is gone. A step another call holds is waited for, bounded; past the
/// bound the remove is refused `Busy`, naming the lock, with nothing
/// changed (C3, S3).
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
    match entity::take_current(&path, entity::WAIT, &held) {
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
/// (C3). A folder it could not remove (the home's `log/sweep.jsonl` says
/// why) refuses `Failed` with nothing changed, so the records that name it
/// stay (F6).
fn sweep_restores(home: &Path, name: &str, staging: bool) -> Result<(), SdkRefusal> {
    if !staging {
        return Ok(());
    }
    let _lock = layerfs_home::lock::home::take(home)?;
    match crate::backup::jobs::restore::sweep(&home.join("store")) {
        0 => Ok(()),
        left => Err(refused(
            "Failed",
            format!(
                "Store {name} was not removed: {left} folder(s) an ended restore left could not \
                 be removed (the home's log/sweep.jsonl says why); nothing was changed, and the \
                 next `store remove` sweeps again"
            ),
        )),
    }
}

/// `left` restore folders, recorded after the remove's first sweep, that a
/// sweep under the final locks could not remove either: the records that
/// name them stay (F6), and the answer says what the remove already
/// deleted, on the machines `deleted` names (S2): never that nothing was
/// removed when bytes are gone.
fn left_meanwhile(name: &str, left: usize, deleted: &[String]) -> SdkRefusal {
    let folders = format!(
        "{left} folder(s) an ended restore recorded meanwhile could not be removed (the home's \
         log/sweep.jsonl says why)"
    );
    let rest = "its records stay, and the next `store remove` sweeps again and finishes";
    let mut refusal = match deleted {
        [] => refused(
            "Failed",
            format!("Store {name} was not removed: {folders}; {rest}"),
        ),
        _ => refused(
            "Failed",
            format!(
                "Store {name} was deleted on machine {}, but {folders}; {rest}",
                deleted.join(", ")
            ),
        ),
    };
    let deleted = deleted.iter().map(SdkValue::text).collect();
    refusal.detail = SdkValue::map([("deleted", SdkValue::List(deleted))]);
    refusal
}

fn remove_store_dir(
    home: &Path,
    name: &str,
    steps: Option<(PathBuf, EntityLock)>,
) -> Result<(), SdkRefusal> {
    std::fs::remove_dir_all(paths::store_dir(home, name)).map_err(failed)?;
    if let Some((path, lock)) = steps {
        lock.remove(&path)?;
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
    if restore_staging(&now) {
        let left = crate::backup::jobs::restore::sweep(&home.join("store"));
        if left > 0 {
            return Err(left_meanwhile(name, left, &[]));
        }
    }
    remove_store_dir(home, name, steps)?;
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
    for on in leftovers {
        left.push(format!(
            "the copy an ended move left on machine {on} was not touched either"
        ));
    }
    Ok(left)
}
