//! `store.remove`: a sqlite Store deleted wherever it is, with its projects.
use crate::admin::record::store::{self, StoreRef};
use crate::admin::route::executor::{self, Executor};
use crate::admin::{host_worker::handoff, record::intent};
use crate::backend::sqlite::family::{advance, begin_maintenance, ended, settle, step_on};
use crate::backend::sqlite::step_request::StoreStep;
use crate::Related;
use layerfs_home::disk::paths;
use layerfs_home::record::intent::{Op, Standing};
use layerfs_home::reply::outcome::{failed, refused, Outcome};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;

/// `store.remove`: deletes a sqlite Store wherever it is, with every project
/// in it. Its backups stay in their buckets. A stopped machine is started
/// before the locks are taken, never under them. It is also the call that
/// clears an unresolved operation on the Store: a gone process's intent
/// does not refuse it; a live one's is `Busy`. A Store whose record this
/// build does not read, or on a machine whose record has no 2.0 name, goes
/// by its records alone, and `left` says what may remain.
pub fn remove(home: &Path, name: &str, related: Related) -> Outcome {
    handoff::recover(home, name, intent::REMOVE, None)?;
    let record = crate::admin::record::settle::touch(
        home,
        name,
        crate::admin::record::settle::Caller::Remove,
    )?;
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
    // the copies an ended move left on other machines, if the record names
    // any: they go too, and `op.args.leftover` (and `leftovers` when
    // multiple) records them so a second `store.remove` finishes an
    // interrupted one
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
        if uncertain {
            let unknown = op.clone().at(phase).as_uncertain();
            let _ = crate::backend::sqlite::family::replace_op(
                home,
                name,
                unknown.id(),
                Some(&unknown),
            );
            unknown.end_in_process();
            unknown.log_uncertain(home, "store", name, &refusal.message);
        } else {
            ended(home, name, &op, phase, &refusal, false, previous.as_ref());
        }
        return Err(refusal);
    }
    let _lock = layerfs_home::lock::home::take(home)?;
    let _store = store::lock(home, name)?;
    if store::StoreRecord::read(home, name)?.is_some_and(|r| {
        crate::admin::record::settle::leftovers(&r)
            .iter()
            .any(|l| l.kind == crate::admin::record::settle::Kind::RestoreStaging)
    }) {
        crate::backup::jobs::restore::sweep(&home.join("store"));
    }
    remove_store_dir(home, name)?;
    Ok(answer(name, Vec::new()))
}

fn remove_store_dir(home: &Path, name: &str) -> Result<(), SdkRefusal> {
    let steps_lock = paths::store_steps_lock(home, name);
    let held_steps = match std::fs::symlink_metadata(&steps_lock) {
        Ok(_) => {
            let held = format!("another Store {name} step held its lock");
            Some(layerfs_home::lock::entity::take_current(
                &steps_lock,
                layerfs_home::lock::entity::WAIT,
                &held,
            )?)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(failed(error)),
    };
    std::fs::remove_dir_all(paths::store_dir(home, name)).map_err(failed)?;
    if let Some(lock) = held_steps {
        lock.remove(&steps_lock)?;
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
fn forget_on_nameless(
    home: &Path,
    name: &str,
    machine: &str,
    related: Related,
) -> Result<Vec<String>, layerfs_protocol::sdk::SdkRefusal> {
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
    if crate::admin::record::settle::leftovers(&now)
        .iter()
        .any(|l| l.kind == crate::admin::record::settle::Kind::RestoreStaging)
    {
        crate::backup::jobs::restore::sweep(&home.join("store"));
    }
    remove_store_dir(home, name)?;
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
