//! `store.move` (#536 §7.3, H1; call surface 2.0): a sqlite Store's file
//! between the machine whose calls run in this process (`native` on macOS
//! and Linux) and another machine, one phase at a time (check, snapshot,
//! send, verify, install, record, retire). One end is always that machine
//! (C13): to a machine's worker from it, or from its machine's worker to
//! it; the phases are the same, only the sides swap. Between two other
//! machines it is refused, naming the move to that machine that comes
//! first; a host with no such machine refuses every move.
use crate::admin::host_worker::handoff::{self, Worker};
use crate::admin::record::intent;
use crate::admin::record::settle::{self, Kind, Leftover};
use crate::admin::record::store::{self, StoreRecord};
use crate::admin::route::executor::{self, Executor};
use crate::admin::stage::stage;
use crate::backend::sqlite::family::{
    advance_stop, begin_maintenance_stoppable, ended_with, progress, settle_stoppable, step,
    step_observed, step_on,
};
use crate::backend::sqlite::move_leftover::retired;
use crate::backend::sqlite::step_request::{StepFrame, StoreStep};
use crate::backend::sqlite::step_run::CHUNK;
use crate::Related;
use layerfs_home::disk;
use layerfs_home::disk::with_field;
use layerfs_home::record::intent::{self as op, Op};
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::shell_word;
use layerfs_home::reply::outcome::{refused, stopped, with_fix, Outcome};
use layerfs_home::reply::values::take_field;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;
use std::sync::atomic::AtomicBool;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// `store.move`: the Store's file from the machine that holds it to `to`.
pub fn move_to(
    home: &Path,
    events: &mut Events<'_>,
    name: &str,
    to: &str,
    related: Related,
) -> Outcome {
    layerfs_home::names::MachineName::parse(to)?;
    transfer(home, events, name, to, related)
}

/// Where the Store goes from and to: from the machine its record names to
/// `to`, one of the two being this computer, or `None` when already on `to`.
fn sides(home: &Path, record: &StoreRecord, to: &str) -> Result<Option<(String, String)>> {
    Ok(super::move_leftover::can_move(home, record, to)?.map(|from| (from, to.to_owned())))
}

fn unchanged(name: &str, to: &str) -> SdkValue {
    SdkValue::map([
        ("moved_bytes", SdkValue::Int(0)),
        ("outcome", SdkValue::text("unchanged")),
        ("store", SdkValue::text(name)),
        ("from", SdkValue::text(to)),
        ("to", SdkValue::text(to)),
    ])
}

#[derive(Default)]
struct Transfer {
    written: Option<Op>,
    // Local to this call. A killed caller still recovers from the send marker.
    partial: bool,
}

fn transfer(
    home: &Path,
    events: &mut Events<'_>,
    name: &str,
    target: &str,
    related: Related,
) -> Outcome {
    let home = home.to_path_buf();
    let mut transfer = Transfer::default();
    let result = run(&home, events, name, target, &mut transfer, related);
    let written = transfer.written;
    let mut settled = Ok(());
    if let (Err((phase, refusal)), Some(op)) = (&result, &written) {
        let stopped = refusal.code == "Stopped";
        // past install both copies exist: a record phase that failed (its
        // lock wait expired, say) leaves the outcome open; a certain install
        // failure put nothing in place; past record the Store is on `to`,
        // and a retire that did not finish leaves `last_transfer` saying so
        let uncertain =
            !stopped && *phase != "retire" && (refusal.code == "Unknown" || *phase == "record");
        // a move that failed certain at `send`, `verify` or `install` keeps
        // its target's partial copy in `leftovers` and drops the intent that
        // named that machine, so the doctor reports it and the next move or
        // remove deletes it there (§7.3 P6; #225 §5.9)
        let partial = transfer.partial && matches!(*phase, "send" | "verify" | "install");
        let leftover_kind = if !uncertain && partial {
            Some(Kind::Partial)
        } else if stopped && *phase == "record" {
            Some(Kind::StoreCopy)
        } else {
            None
        };
        settled = ended_with(
            &home,
            name,
            op,
            phase,
            refusal,
            uncertain,
            |record, settled| {
                let Some(kind) = leftover_kind else {
                    return record;
                };
                let Some(to) = settled.args().get_text("to").map(str::to_owned) else {
                    return record;
                };
                settle::add_leftover(
                    record,
                    Leftover {
                        kind,
                        on: to,
                        by: settled.id().to_owned(),
                        at: disk::now_ms(),
                    },
                )
            },
        );
    }
    let verb = "store move";
    result
        .map_err(|(phase, mut refusal)| {
            // past record the Store is on `to`: a retire that did not finish
            // says which machine now holds it and which copy stayed
            if phase == "retire" {
                if let Some(op) = &written {
                    let from = op.args().get_text("from").unwrap_or("");
                    let to = op.args().get_text("to").unwrap_or("");
                    // a copy already deleted is never reported as kept (S2)
                    let gone = refusal.detail.get("retired") == Some(&SdkValue::Bool(true));
                    let source = if gone {
                        format!("source copy on {from} was retired, its record not updated")
                    } else {
                        format!("source copy on {from} was not retired")
                    };
                    refusal.message = format!(
                    "{verb}, {phase}: Store {name} is now on {to} (authority switched to {to}; \
                     {source}: {})",
                    refusal.message
                );
                    refusal.detail = with_field(refusal.detail, "authority", SdkValue::text(to));
                    refusal.detail = with_field(refusal.detail, "source", SdkValue::text(from));
                    refusal.detail = with_field(refusal.detail, "retired", SdkValue::Bool(gone));
                    refusal.detail = with_field(refusal.detail, "phase", SdkValue::text(phase));
                    return refusal;
                }
            }
            refusal.message = format!("{verb}, {phase}: {}", refusal.message);
            refusal.detail = with_field(refusal.detail, "phase", SdkValue::text(phase));
            refusal
        })
        .map_err(|refusal| intent::with_settle(refusal, settled))
}

/// The check phase, then the rest once `op` is written into `written`.
fn run(
    home: &Path,
    events: &mut Events<'_>,
    name: &str,
    target: &str,
    transfer: &mut Transfer,
    related: Related,
) -> Phased<SdkValue> {
    let home = home.to_path_buf();
    let stop_flag = events.stop().share();
    let stop_check = |r: SdkRefusal, where_machine: Option<&str>| {
        if r.code == "Stopped" {
            stopped(Some("check"), false, where_machine)
        } else {
            r
        }
    };
    if events.stopped() {
        let where_machine = store::sqlite_machine(&home, name);
        return Err((
            "check",
            stopped(Some("check"), false, where_machine.as_deref()),
        ));
    }
    // check, before `op` and outside the locks: the Store's side, both
    // machines, the target's file and its free disk; the side again under
    // the locks, where `op` is written
    progress(events, "check", None);
    let record = at("check", StoreRecord::of(&home, name))?;
    if events.stopped() {
        return Err((
            "check",
            stopped(Some("check"), false, record.sqlite_machine()),
        ));
    }
    if matches!(sides(&home, &record, target), Ok(None)) {
        let record = match at(
            "check",
            crate::admin::record::settle::settle_dead(&home, name),
        )? {
            Some(settled) => settled,
            None => record,
        };
        at("check", record.admit_machine(&home))?;
        at("check", record.unheld())?;
        at("check", intent::clear_last_op(&home, name, intent::MOVE))?;
        at("check", entries_where_held(&home, name))?;
        return Ok(unchanged(name, target));
    }
    // first the copy an ended move left, which this call clears
    at(
        "check",
        super::move_leftover::resolve(&home, name, related, Some(&stop_flag))
            .map_err(|r| stop_check(r, record.sqlite_machine())),
    )?;
    let record = at("check", StoreRecord::of(&home, name))?;
    at("check", record.unheld())?;
    let Some((from, to)) = at("check", sides(&home, &record, target))? else {
        at("check", intent::clear_last_op(&home, name, intent::MOVE))?;
        at("check", entries_where_held(&home, name))?;
        return Ok(unchanged(name, target));
    };
    // what holds the Store is refused before any machine is reached
    let worker = handoff::observe(&home, &record);
    at(
        "check",
        held_now(&home, name, related, worker.as_ref(), Some(&stop_flag))
            .map_err(|r| stop_check(r, Some(&from))),
    )?;
    crate::data::project::export::sweep_dead_staging(&home, name, record.binding());
    at(
        "check",
        crate::data::project::record::settle::settle_store_projects(&home, name),
    )?;
    let (mut source, mut target_side) = at("check", reach(&home, name, &from, &to))?;
    let args = SdkValue::map([("from", SdkValue::text(&from)), ("to", SdkValue::text(&to))]);
    let op = at("check", Op::begin(intent::MOVE, "check", args))?;
    let binding = record
        .binding()
        .ok_or_else(|| ("check", refused("InvalidInput", "Store record binding")))?;
    let begun = begin_maintenance_stoppable(
        &home,
        name,
        &op,
        related,
        worker,
        Some(&stop_flag),
        |record| {
            if record.binding() != Some(binding)
                || sides(&home, record, target)? != Some((from.clone(), to.clone()))
            {
                return Err(refused(
                    "Conflict",
                    format!("Store {name} moved meanwhile; nothing was sent"),
                ));
            }
            Ok(())
        },
    )
    .map_err(|r| stop_check(r, Some(&from)));
    let ((), worker) = at("check", begun)?;
    at(
        intent::WORKER_CLOSE,
        handoff::finish_stoppable(
            &home,
            name,
            &op,
            worker.as_ref(),
            Some(related),
            Some(&stop_flag),
        )
        .map_err(|r| stop_check(r, Some(&from))),
    )?;
    let op = transfer.written.insert(op);
    let _lease = at(
        "check",
        settle_stoppable(&home, name, related, op, Some(&stop_flag))
            .map_err(|r| stop_check(r, Some(&from))),
    )?;
    // Worker retirement clears its whole folder. Host retirement keeps
    // the home, including any fixed staging slots left by a killed backup.
    let dir = disk::paths::store_dir(&home, name);
    for slot in ["backup.staging", "store.sqlite.backup"] {
        match std::fs::symlink_metadata(dir.join(slot)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            _ => {
                at(
                    "check",
                    crate::backup::jobs::create::clear_staging(&home, name),
                )?;
                break;
            }
        }
    }
    stage!("store.move", "AfterCheck", events.stopped());
    phases(
        &home,
        events,
        transfer,
        name,
        (&from, &mut source, binding),
        (&to, &mut target_side),
    )
}

/// Refuses `InUse` while leases or Sandbox records hold Store `name`,
/// read under the Store's lock (stale leases are dropped there). The
/// check is repeated where `op` is written.
fn held_now(
    home: &Path,
    name: &str,
    related: Related,
    worker: Option<&Worker>,
    stop: Option<&AtomicBool>,
) -> Result<()> {
    let _home = layerfs_home::lock::home::take_stoppable(home, stop)?;
    let _store = crate::admin::record::store::lock_stoppable(home, name, stop)?;
    let record = StoreRecord::of(home, name)?;
    related.check_idle(home, name, Worker::candidate(worker, home, &record)?)
}

/// The headroom a target keeps beyond the Store's bytes: at least 1 GiB,
/// and a tenth of the Store when that is more.
pub const HEADROOM: u64 = 1 << 30;

/// Both machines' executors, once each answers: the target holds no Store
/// file named `name` and has the Store's bytes (with its write-ahead log)
/// plus [`HEADROOM`] free (#536 §7.3, §11 item 7). A stopped machine is
/// `Unavailable`, with `layerfs machine start` as its fix (#535 D11).
fn reach(home: &Path, name: &str, from: &str, to: &str) -> Result<(Executor, Executor)> {
    // the Store is blocked by a source machine with no vm_name (LF10)
    let mut source =
        executor::on_machine(home, from).map_err(|why| executor::blocked(name, from, why))?;
    let mut target = executor::on_machine(home, to)?;
    for (machine, executor) in [(from, &mut source), (to, &mut target)] {
        if let Executor::Worker(worker) = executor {
            let start = format!(
                "layerfs machine start {machine}",
                machine = shell_word(machine)
            );
            worker.ready().map_err(|refusal| with_fix(refusal, start))?;
        }
    }
    let held = step_on(home, &mut source, name, StoreStep::Stat)?;
    let there = step_on(home, &mut target, name, StoreStep::Stat)?;
    if !held.get_bool("guarded_copy") || !there.get_bool("guarded_copy") {
        return Err(refused(
            "Unsupported",
            "the worker cannot protect a Store copy",
        ));
    }
    if matches!(there.get("exists"), Some(SdkValue::Bool(true))) {
        return Err(refused(
            "Exists",
            format!("machine {to} already holds a Store file named {name}"),
        ));
    }
    // Cleanup has already had its chance. Never assign a fresh owner
    // to unresolved staging, including an empty file. Older workers
    // reported only the length.
    if there.get_bool("incoming") || there.get_int("incoming_bytes").unwrap_or(0) > 0 {
        return Err(refused(
            "Conflict",
            "the destination has unresolved staging",
        ));
    }
    let size = |field| held.get_int(field).unwrap_or(0).max(0) as u64;
    let bytes = size("bytes").saturating_add(size("wal_bytes"));
    let Some(free) = there.get_int("free") else {
        return Err(refused(
            "Failed",
            format!("machine {to}'s worker answered no free disk"),
        ));
    };
    let headroom = HEADROOM.max(bytes / 10);
    let needed = bytes.saturating_add(headroom);
    let free = free.max(0) as u64;
    if free < needed {
        let mut refusal = refused(
            "Capacity",
            format!("machine {to} has {free} bytes free; Store {name} needs {needed} ({bytes} bytes and {headroom} of headroom)"),
        );
        let int = |n: u64| SdkValue::Int(n.min(i64::MAX as u64) as i64);
        refusal.detail = SdkValue::map([("needed", int(needed)), ("free", int(free))]);
        return Err(refusal);
    }
    Ok((source, target))
}

type Phased<T> = std::result::Result<T, (&'static str, SdkRefusal)>;

fn at<T>(phase: &'static str, result: Result<T>) -> Phased<T> {
    result.map_err(|refusal| (phase, refusal))
}

/// Completes the incomplete project records of Store `name` from the Store
/// file on this kernel (#749), before a worker's copy and the entries it
/// keeps are retired. Best effort: a record left incomplete does not fail
/// the move, which has installed the Store already; each is a line of
/// `log/repair.jsonl`, naming the project (none when the Store's records
/// were not read at all) and why.
fn complete_records(home: &Path, name: &str, call: &str) {
    let left = match StoreRecord::of(home, name) {
        Ok(record) => crate::data::project::record::restored::complete_existing(
            home,
            name,
            &record,
            &disk::paths::store_file(home, name),
        ),
        Err(refusal) => vec![(String::new(), refusal.message)],
    };
    for (project, why) in left {
        let project = Some(project.as_str()).filter(|project| !project.is_empty());
        repair_line(home, call, name, project, &why);
    }
}

/// One line of `log/repair.jsonl` for call `call` on Store `name`: project
/// `project` (none for the whole Store) was left as it was, and why.
fn repair_line(home: &Path, call: &str, name: &str, project: Option<&str>, why: &str) {
    let _ = disk::log_line(
        home,
        "repair.jsonl",
        &SdkValue::map([
            ("at", SdkValue::Int(disk::now_ms())),
            ("call", SdkValue::text(call)),
            ("store", SdkValue::text(name)),
            ("project", SdkValue::opt_text(project.map(str::to_owned))),
            ("message", SdkValue::text(why)),
        ]),
    );
}

/// The entries step for Store `name` on `executor`, by the Store's record:
/// the worker rebuilds the project entries it keeps beside the Store from
/// the file it holds ([`restored::write_entries`]).
///
/// [`restored::write_entries`]: crate::data::project::record::restored::write_entries
fn write_entries(
    home: &Path,
    executor: &mut Executor,
    name: &str,
    owner: Option<&str>,
) -> Result<()> {
    let record = StoreRecord::of(home, name)?.into_record();
    let frame = StepFrame {
        store: name.to_owned(),
        store_record: Some(record),
        step: StoreStep::Entries,
    };
    let answer = match owner {
        None => step(home, executor, &frame)?,
        Some(id) => {
            let answer = step(home, executor, &frame.placement(id))?;
            if answer.get_text("installed_by") != Some(id) {
                return Err(refused(
                    "Unknown",
                    "target did not confirm the installed copy",
                ));
            }
            answer
        }
    };
    if let Some(why) = answer.get_text("repair_error") {
        repair_line(home, intent::MOVE, name, None, why);
    }
    if let Some(SdkValue::List(left)) = answer.get("left") {
        for item in left {
            let project = item.get_text("project");
            let why = item.get_text("message").unwrap_or("not written");
            repair_line(home, intent::MOVE, name, project, why);
        }
    }
    Ok(())
}

/// A move to the machine Store `name` is already on writes the project
/// entries that machine's worker keeps beside it, where they are missing
/// or incomplete: the repair for a Store a move before the entries step
/// brought there. Nothing for a Store this computer runs; a worker that
/// does not answer refuses, with `layerfs machine start` as its fix.
fn entries_where_held(home: &Path, name: &str) -> Result<()> {
    let record = StoreRecord::of(home, name)?;
    let Some(machine) = record.sqlite_machine().map(str::to_owned) else {
        return Ok(());
    };
    let mut executor = executor::on_machine(home, &machine)?;
    if let Executor::Worker(worker) = &mut executor {
        let start = format!(
            "layerfs machine start {machine}",
            machine = shell_word(&machine)
        );
        worker.ready().map_err(|refusal| with_fix(refusal, start))?;
        write_entries(home, &mut executor, name, None)?;
    }
    Ok(())
}

fn phases(
    home: &Path,
    events: &mut Events<'_>,
    transfer: &mut Transfer,
    name: &str,
    (from, source, binding): (&str, &mut Executor, &[u8]),
    (to, target): (&str, &mut Executor),
) -> Phased<SdkValue> {
    let op = transfer.written.as_mut().expect("move admitted");
    let stop_here = |phase: &'static str| {
        let committed = phase == "retire";
        let machine = if committed { to } else { from };
        (phase, stopped(Some(phase), committed, Some(machine)))
    };
    let phase_error = |phase| {
        move |r: SdkRefusal| {
            if r.code == "Stopped" {
                stop_here(phase)
            } else {
                (phase, r)
            }
        }
    };
    if events.stopped() {
        return Err(stop_here("check"));
    }
    let home = home.to_path_buf();
    // the Store's record travels with the snapshot: a crashed opener's
    // leftover write-ahead log is checkpointed through its binding
    let owned = |phase| {
        let record = at(phase, StoreRecord::of(&home, name))?;
        if record.binding() != Some(binding)
            || record.sqlite_machine() != Some(from)
            || record.field(op::FIELD) != Some(op.to_record())
        {
            return Err((phase, refused("Conflict", "move ownership changed")));
        }
        Ok(record)
    };
    let store_record = owned("snapshot")?;
    progress(events, "snapshot", None);
    if events.stopped() {
        return Err(stop_here("snapshot"));
    }
    let snapshot = step_observed(
        &home,
        events,
        "snapshot",
        source,
        &StepFrame {
            store: name.to_owned(),
            store_record: Some(store_record.into_record()),
            step: StoreStep::Snapshot,
        }
        .placement(op.id()),
    )
    .map_err(phase_error("snapshot"))?;
    let total = snapshot
        .get_int("bytes")
        .and_then(|n| u64::try_from(n).ok())
        .ok_or_else(|| ("snapshot", refused("Failed", "missing snapshot length")))?;
    stage!("store.move", "AfterSnapshot", events.stopped());
    if events.stopped() {
        return Err(stop_here("snapshot"));
    }
    // send, in pieces through this process
    let mut offset = 0u64;
    // Only send can create staging. A dead snapshot must not require
    // contacting the target just to remove the untouched local Store.
    {
        let _lock = store::lock_stoppable(&home, name, Some(events.stop_flag()))
            .map_err(phase_error("snapshot"))?;
        let record = owned("snapshot")?;
        let next = op.clone().at("send");
        record
            .with(op::FIELD, next.to_record().clone())
            .write(&home)
            .map_err(phase_error("snapshot"))?;
        *op = next;
    }
    progress(events, "send", Some((0, total)));
    loop {
        if events.stopped() {
            return Err(stop_here("send"));
        }
        let mut piece = at(
            "send",
            step(
                &home,
                source,
                &StepFrame::on(
                    name,
                    StoreStep::Read {
                        offset,
                        len: CHUNK,
                        staged: false,
                    },
                )
                .placement(op.id()),
            ),
        )?;
        if events.stopped() {
            return Err(stop_here("send"));
        }
        let bytes = match take_field(&mut piece, "bytes") {
            Some(SdkValue::Bytes(bytes)) => bytes,
            _ => return Err(("send", refused("Failed", "missing snapshot bytes"))),
        };
        let len = bytes.len() as u64;
        if len != CHUNK.min(total - offset) {
            return Err(("send", refused("Failed", "snapshot length changed")));
        }
        let write = super::family::dispatch_step(
            &home,
            target,
            std::borrow::Cow::Owned(
                StepFrame::on(name, StoreStep::Write { offset, bytes }).placement(op.id()),
            ),
        );
        // Only a collision on the first write proves we created nothing.
        // Older workers also answer Exists if a Store appears mid-transfer.
        if offset == 0 {
            transfer.partial = !matches!(&write, Err(r) if r.code == "Exists");
        }
        let ack = at("send", write)?;
        offset += len;
        if ack.get_int("bytes") != Some(offset as i64) {
            return Err(("send", refused("Unknown", "unconfirmed staged bytes")));
        }
        progress(events, "send", Some((offset, total)));
        stage!("store.move", "DuringSend", events.stopped());
        if events.stopped() {
            return Err(stop_here("send"));
        }
        if offset == total {
            break;
        }
    }
    stage!("store.move", "AfterSend", events.stopped());
    // verify, install
    progress(events, "verify", None);
    if events.stopped() {
        return Err(stop_here("verify"));
    }
    let text = |field| snapshot.get_text(field).map(str::to_owned);
    let digest = StoreStep::Verify {
        bytes: snapshot.get_int("bytes"),
        sha256: text("sha256"),
        heads: text("heads"),
    };
    let verified = step_observed(
        &home,
        events,
        "verify",
        target,
        &StepFrame::on(name, digest).placement(op.id()),
    )
    .map_err(phase_error("verify"))?;
    for key in ["bytes", "sha256", "heads"] {
        if verified.get(key).is_none() || verified.get(key) != snapshot.get(key) {
            return Err(("verify", refused("Failed", "unconfirmed Store digest")));
        }
    }
    stage!("store.move", "AfterVerify", events.stopped());
    if events.stopped() {
        return Err(stop_here("install"));
    }
    // install puts the target's copy in place, which no step undoes with
    // certainty: from here until the record names the target a crash leaves
    // both copies, so the intent is written uncertain before it (H4–H6); the
    // next move deletes the copy the record does not name
    progress(events, "install", None);
    advance_stop(&home, name, op, "install", Some(events.stop_flag()))
        .map_err(phase_error("install"))?;
    let installed = step_observed(
        &home,
        events,
        "install",
        target,
        &StepFrame::on(name, StoreStep::Install).placement(op.id()),
    )
    .map_err(phase_error("install"))?;
    if installed.get_text("installed").is_none_or(str::is_empty) {
        return Err(("install", refused("Unknown", "unconfirmed installation")));
    }
    stage!("store.move", "AfterInstall", events.stopped());
    // record: the Store is on `to` from here on. The same write records
    // that the source's copy is not yet retired and keeps `op`, certain, at
    // retire while it is: a retire that does not finish leaves a Store in
    // use on `to` and a copy the next move deletes first
    progress(events, "record", None);
    if events.stopped() {
        return Err(stop_here("record"));
    }
    if matches!(source, Executor::Local) || matches!(target, Executor::Local) {
        complete_records(&home, name, op.name());
    }
    let last = SdkValue::map([
        ("call", SdkValue::text(op.name())),
        ("from", SdkValue::text(from)),
        ("to", SdkValue::text(to)),
        ("at", SdkValue::Int(disk::now_ms())),
        ("bytes", SdkValue::Int(total as i64)),
        (
            "sha256",
            snapshot.get("sha256").cloned().unwrap_or_default(),
        ),
        ("heads", snapshot.get("heads").cloned().unwrap_or_default()),
        ("by", SdkValue::text(op.id())),
    ]);
    stage!("store.move", "BeforeRecord", events.stopped());
    let installed = match target {
        Executor::Local => {
            let (_, lock) = at(
                "record",
                super::step_run::take_step_lock(&home, name, std::time::Duration::ZERO),
            )?;
            Some(lock)
        }
        Executor::Worker(_) => {
            at("record", write_entries(&home, target, name, Some(op.id())))?;
            None
        }
    };
    let published = at(
        "record",
        (|| {
            let _store =
                store::lock_stoppable(&home, name, Some(events.stop_flag())).map_err(|r| {
                    if r.code == "Stopped" {
                        stopped(Some("record"), false, Some(from))
                    } else {
                        r
                    }
                })?;
            if events.stopped() {
                return Err(stopped(Some("record"), false, Some(from)));
            }
            let record = StoreRecord::of(&home, name)?;
            if record.binding() != Some(binding)
                || record.sqlite_machine() != Some(from)
                || record.field(op::FIELD) != Some(op.to_record())
            {
                return Err(refused("Busy", format!("Store {name} changed during move")));
            }
            if let Some(lock) = &installed {
                let file = disk::paths::store_file(&home, name);
                let _store_x = crate::backend::drain::store_x_guard(&file)?;
                super::copy::require(lock, &super::copy::fingerprint(&file, op.id(), "copy")?)?;
            }
            let record = record.with("machine", SdkValue::text(to));
            let record = record.with("last_transfer", last);
            let record = settle::add_leftover(
                record,
                Leftover {
                    kind: Kind::StoreCopy,
                    on: from.to_owned(),
                    by: op.id().to_owned(),
                    at: disk::now_ms(),
                },
            );
            let next = op.clone().at("retire");
            let retiring = with_field(next.to_record().clone(), "uncertain", SdkValue::Bool(false));
            let published = record.with(op::FIELD, retiring);
            let marker = published
                .op()
                .ok_or_else(|| refused("Conflict", "missing retire marker"))?;
            published.write(&home)?;
            *op = marker;
            Ok(published)
        })(),
    )?;
    drop(installed);
    stage!("store.move", "AfterRecord", events.stopped());
    // retire the source's copy: the file in this process's home, on a
    // machine whose calls run here (its folder holds the home's records), or the Store's whole folder under a worker's root,
    // with the project entries a worker keeps there
    progress(events, "retire", None);
    if events.stopped() {
        return Err(stop_here("retire"));
    }
    let now = at("retire", StoreRecord::of(&home, name))?;
    // No later record can grant the original move new deletion rights.
    if now.sqlite_machine() != Some(to) || now.binding() != Some(binding) {
        // This record can no longer identify the owner or settle our move.
        transfer.written = None;
        let mut cause = refused(
            "Conflict",
            "move authority changed before source retirement",
        );
        cause.detail = SdkValue::map([
            ("source", SdkValue::text(from)),
            ("retired", SdkValue::Bool(false)),
        ]);
        return Err(("retire", cause));
    }
    if [op::FIELD, "last_transfer", store::LEFTOVERS]
        .iter()
        .any(|key| now.field(key) != published.field(key))
    {
        return Err(("retire", refused("Conflict", "move authority changed")));
    }
    drop((now, published));
    let retire = match source {
        Executor::Local => StoreStep::Retire,
        Executor::Worker(_) => StoreStep::Remove,
    };
    step_observed(
        &home,
        events,
        "retire",
        source,
        &StepFrame::on(name, retire).placement(op.id()),
    )
    .map_err(phase_error("retire"))?;
    stage!("store.move", "AfterRetire", events.stopped());
    // the source's copy is gone: no stop is read from here on, and the
    // bookkeeping that says so runs to its end (S2, B4); a record that
    // cannot be written still answers that the copy was retired
    retired(&home, name, op).map_err(|mut refusal| {
        refusal.detail = with_field(refusal.detail, "retired", SdkValue::Bool(true));
        ("retire", refusal)
    })?;
    Ok(SdkValue::map([
        ("moved_bytes", SdkValue::Int(total as i64)),
        ("outcome", SdkValue::text("moved")),
        ("store", SdkValue::text(name)),
        ("from", SdkValue::text(from)),
        ("to", SdkValue::text(to)),
        (
            "heads_sha256",
            snapshot.get("heads").cloned().unwrap_or_default(),
        ),
    ]))
}
