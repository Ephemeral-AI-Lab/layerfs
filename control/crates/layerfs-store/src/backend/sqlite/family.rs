//! The sqlite half of the `store` family (#533 step 8, H §7.3; call surface
//! 2.0): create, remove and move. A move and a remove read leases under
//! the home lock and the Store's lock (#536 §8), refuse `InUse` and write
//! the record's `op` (#536 §7.1), which refuses every later lease and
//! operation; then, past the locks, they close this process's own open copy
//! and find the Store idle once more before any step. The locks are held
//! only for those checks and record writes: never across a machine start, a
//! Store step or Store I/O. A move runs its phases once each (check,
//! snapshot, send, verify, install, record, retire), each written to `op`
//! as it starts; a failure names its phase and keeps whatever exists. An
//! uncertain step (`Unknown`, or any failure of the record phase, after
//! both copies exist) keeps both copies, leaves `op` marked uncertain and
//! is logged to `log/uncertain.jsonl`; nothing is cleaned up on a guess.
//! A phase a crash would leave unknown (a move's install and record, a
//! remove's remove, a create's create on a machine) is written uncertain
//! before it starts; a new move first deletes the copy such an ended one
//! left. This file holds each call's entry and the steps the calls share;
//! each call's body is in its own file (`create`, `remove`,
//! `transfer/phases` for a move). `store.list` and `store.get` are the
//! kind-neutral root's (`list`, `get`).
use crate::admin::host_worker::handoff::Worker;
use crate::admin::open::lease;
use crate::admin::record::intent;
use crate::admin::record::store::{self, StoreRecord};
use crate::admin::route::executor::Executor;
use crate::backend::sqlite::step_request::{StepFrame, StoreStep};
use crate::Related;
use layerfs_home::disk::paths;
use layerfs_home::lock::entity::EntityLock;
use layerfs_home::record::intent::{self as op, Op};
use layerfs_home::reply::events::{Events, PhaseUpdate};
use layerfs_home::reply::outcome::{refused, stopped, Outcome};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::borrow::Cow;
use std::path::Path;
use std::sync::atomic::AtomicBool;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// One step on the machine that holds a Store's file: in this process, or
/// its worker's `store.file` frame.
pub fn step(home: &Path, executor: &mut Executor, frame: &StepFrame) -> Outcome {
    dispatch_step(home, executor, Cow::Borrowed(frame))
}

pub(super) fn dispatch_step(
    home: &Path,
    executor: &mut Executor,
    frame: Cow<'_, StepFrame>,
) -> Outcome {
    match executor {
        Executor::Local => crate::backend::sqlite::step_run::run(home, &frame),
        Executor::Worker(worker) => {
            worker.call("store.file", frame.into_owned().into_encoded(), &mut |_| {})
        }
    }
}

/// [`step`] `step` on Store `name`.
pub fn step_on(home: &Path, executor: &mut Executor, name: &str, step: StoreStep) -> Outcome {
    dispatch_step(home, executor, Cow::Owned(StepFrame::on(name, step)))
}

/// [`step`], passing on the events a worker sends and reporting a local
/// step's own byte progress (the hashing of a `snapshot` or `verify`) as
/// phase `phase` (#536 §10b). A worker's answer that sent no final count
/// still ends at its whole `bytes`.
pub fn step_observed(
    home: &Path,
    events: &mut Events<'_>,
    phase: &str,
    executor: &mut Executor,
    frame: &StepFrame,
) -> Outcome {
    if events.stopped() {
        return Err(stopped(Some(phase), false, None));
    }
    match executor {
        Executor::Local => {
            let stop_flag = events.stop().share();
            if matches!(frame.step.name(), "snapshot" | "verify") {
                crate::backend::sqlite::step_run::run_observed_stoppable(
                    home,
                    frame,
                    Some(stop_flag.as_ref()),
                    &mut |done, total| progress(events, phase, Some((done, total))),
                )
            } else {
                events.run_alive(phase, || {
                    crate::backend::sqlite::step_run::run_observed_stoppable(
                        home,
                        frame,
                        Some(stop_flag.as_ref()),
                        &mut |_, _| {},
                    )
                })?
            }
        }
        Executor::Worker(worker) => {
            let stop = events.stop().clone();
            // a delete, once sent, runs to its end on the worker: no event
            // of it answers `Stopped`, which would report a deleted copy as
            // kept (S2, B4)
            let stoppable = !matches!(frame.step, StoreStep::Retire | StoreStep::Remove);
            let (saw_final, result) = events.run_phased(Some(phase), |tx| {
                let mut saw_final = false;
                let mut on_event = |event: SdkValue| -> Result<()> {
                    if stoppable && stop.requested() {
                        return Err(stopped(Some(phase), false, None));
                    }
                    if let Some(p) = event.get("progress") {
                        let (done, total) = (p.get_int("done"), p.get_int("total"));
                        if done.is_some() && done == total {
                            saw_final = true;
                        }
                    }
                    let _ = tx.send(PhaseUpdate::Event(event));
                    Ok(())
                };
                let result = worker.call_until("store.file", frame.encode(), &mut on_event);
                (saw_final, result)
            })?;
            let result = result?;
            if matches!(frame.step.name(), "snapshot" | "verify") && !saw_final {
                if let Some(bytes) = result.get_int("bytes").filter(|&b| b >= 0) {
                    let total = bytes as u64;
                    progress(events, phase, Some((total, total)));
                }
            }
            Ok(result)
        }
    }
}

/// Starts a move or a remove: under the home lock (the Sandbox check) and
/// the Store's lock, re-reads the record, lets `check` refuse it or answer
/// what the call needs, finds the Store idle and writes `op` into the
/// record, which refuses every later lease. Answers `check`'s answer.
pub fn begin<T>(
    home: &Path,
    name: &str,
    op: &Op,
    related: Related,
    check: impl FnOnce(&StoreRecord) -> Result<T>,
) -> Result<T> {
    begin_maintenance(home, name, op, related, None, check).map(|(answer, _)| answer)
}

pub(crate) fn begin_maintenance<T>(
    home: &Path,
    name: &str,
    op: &Op,
    related: Related,
    worker: Option<Worker>,
    check: impl FnOnce(&StoreRecord) -> Result<T>,
) -> Result<(T, Option<Worker>)> {
    begin_maintenance_stoppable(home, name, op, related, worker, None, check)
}

pub(crate) fn begin_maintenance_stoppable<T>(
    home: &Path,
    name: &str,
    op: &Op,
    related: Related,
    worker: Option<Worker>,
    stop: Option<&AtomicBool>,
    check: impl FnOnce(&StoreRecord) -> Result<T>,
) -> Result<(T, Option<Worker>)> {
    let _lock = layerfs_home::lock::home::take_stoppable(home, stop)?;
    let _store = store::lock_stoppable(home, name, stop)?;
    let record = StoreRecord::of(home, name)?;
    // A caller may have reserved this exact intent through intent::begin.
    if op.phase() == intent::WORKER_CLOSE
        || record.field(op::FIELD) != Some(op.to_record())
        || !op.mine()
    {
        record.require_settled()?;
    }
    record.admit_machine(home)?;
    let answer = check(&record)?;
    let holder = Worker::holder(worker.as_ref(), home, name, &record)?;
    related.check_idle(home, name, holder)?;
    let has_holder = holder.is_some();
    let worker = worker.filter(|_| has_holder);
    let recorded = worker
        .as_ref()
        .map_or_else(|| op.clone(), |worker| worker.fence(op));
    record
        .with(op::FIELD, recorded.to_record().clone())
        .write(home)?;
    Ok((answer, worker))
}

/// Removal already owns the durable intent. Take the external lock
/// directly instead of creating a PID file just to unlink it before removal.
pub fn settle(home: &Path, name: &str, related: Related, op: &Op) -> Result<EntityLock> {
    settle_with(home, name, related, op, None, lease::exclude_locked)
}

pub(crate) fn settle_stoppable(
    home: &Path,
    name: &str,
    related: Related,
    op: &Op,
    stop: Option<&AtomicBool>,
) -> Result<lease::Lease> {
    let claim = match op.name() {
        intent::MOVE => lease::hold_step_locked,
        _ => lease::hold_exclusive_locked,
    };
    settle_with(home, name, related, op, stop, claim)
}

// Close outside the record locks. Recheck ownership, leases and Sandbox
// users under the locks before admitting any maintenance file access.
fn settle_with<T>(
    home: &Path,
    name: &str,
    related: Related,
    op: &Op,
    stop: Option<&AtomicBool>,
    claim: impl FnOnce(&Path, &str) -> Result<T>,
) -> Result<T> {
    crate::admin::open::close::close(&paths::store_file(home, name))?;
    let _lock = layerfs_home::lock::home::take_stoppable(home, stop)?;
    let _store = store::lock_stoppable(home, name, stop)?;
    let current = StoreRecord::of(home, name)?;
    if !current
        .op()
        .is_some_and(|held| held.id() == op.id() && held.mine())
    {
        return Err(refused(
            "Conflict",
            "the Store's maintenance intent changed",
        ));
    }
    if lease::held_here(home, name) {
        return Err(refused(
            "InUse",
            format!("Store {name} is in use in this process"),
        ));
    }
    (related.store_idle)(home, name)?;
    claim(home, name)
}

/// Under the Store's lock, replaces the record's `op` with `op` (`None`
/// drops it) while it is still the operation `id` ([`intent::replace`]).
pub fn replace_op(home: &Path, name: &str, id: &str, op: Option<&Op>) -> Result<()> {
    intent::replace(home, name, id, op)
}

/// `op` moved to `phase`, in the record too.
pub fn advance(home: &Path, name: &str, op: &mut Op, phase: &str) -> Result<()> {
    advance_stop(home, name, op, phase, None)
}

pub(crate) fn advance_stop(
    home: &Path,
    name: &str,
    op: &mut Op,
    phase: &str,
    stop: Option<&AtomicBool>,
) -> Result<()> {
    intent::advance_stop(home, name, op, phase, stop)
}

/// Ends a move, a remove or a create that failed or stopped at `phase` after
/// writing `op`: a certain failure drops it; a
/// cooperative stop settles it into `last_op`; an uncertain one keeps it,
/// marked uncertain, and is logged to `log/uncertain.jsonl`. An end that
/// could not be written is answered ([`intent::unended`]) for the caller
/// to carry beside `refusal` ([`intent::with_settle`], S4, B6).
pub fn ended(
    home: &Path,
    name: &str,
    op: &Op,
    phase: &str,
    refusal: &SdkRefusal,
    uncertain: bool,
) -> Result<()> {
    ended_with(home, name, op, phase, refusal, uncertain, |r, _| r)
}

/// [`ended`], applying `extra` under the Store's lock on definite outcomes.
pub(crate) fn ended_with(
    home: &Path,
    name: &str,
    op: &Op,
    phase: &str,
    refusal: &SdkRefusal,
    uncertain: bool,
    extra: impl FnOnce(StoreRecord, &Op) -> StoreRecord,
) -> Result<()> {
    intent::end_refusal_at(home, name, op, Some(phase), refusal, uncertain, extra)
}

/// `{ phase, done, total }` (#536 §10b): `done` and `total` are bytes
/// while bytes are sent (`bytes`), and null in every other phase.
pub fn progress(events: &mut Events<'_>, phase: &str, bytes: Option<(u64, u64)>) {
    let count = |n: u64| SdkValue::Int(n as i64);
    let (done, total) = match bytes {
        Some((done, total)) => (count(done), count(total)),
        None => (SdkValue::Null, SdkValue::Null),
    };
    events.progress(SdkValue::map([
        ("phase", SdkValue::text(phase)),
        ("done", done),
        ("total", total),
    ]));
}
