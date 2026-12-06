//! One bounded maintenance step under a held Workspace lock: the overlay's
//! own turn (at most one page of 14 payload cells or 64 rows) in its own
//! transaction, counted only in the maintenance totals.
use super::super::{
    jobs::retain_panic,
    state::{elapsed, HandBack, Shared, State},
};
use crate::{JobWork, ServiceClass};
use layerfs_overlay::{OpenDisposals, Overlay, OverlayError, CELL_BYTES, RUN_BYTES, WRITE_WINDOW};
use std::{
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{atomic::Ordering, Arc, LockResult, MutexGuard},
    time::Instant,
};

/// Mutation bytes that may stay unmatched before a mutation helps. It bounds
/// what writing can add on top of the queue while the thread gets no turn.
const OWED_LIMIT: u64 = 8 << 20;
/// The least a mutation is charged and a step is credited, so one step always
/// matches at least one mutation that wrote no or little payload.
const OWED_FLOOR: u64 = CELL_BYTES as u64;
/// The most steps one mutation runs. A step of a dense layer drops one run,
/// so this is twice what matches the largest write.
const HELP_STEPS: usize = 2 * WRITE_WINDOW / RUN_BYTES;
/// While a queue waits and the file can grow by less than this, a mutation
/// runs the queue out first (`make_room`).
const ROOM_FLOOR: u64 = 64 << 20;

/// Whether a step of this Workspace can run: its connection serves, no
/// unmount holds it, no failure stopped it and work may be ready.
fn ready(shared: &Shared, state: &State) -> bool {
    !state.stopping
        && state.failure.is_none()
        && state.maintenance_error.is_none()
        && shared.held.load(Ordering::Acquire) == 0
        && state
            .db
            .as_deref()
            .is_some_and(Overlay::maintenance_pending)
}
/// Whether a step may run now: `ready`, and no deferred job left the queue
/// for later.
pub fn due(shared: &Shared, state: &State) -> bool {
    !shared.deferred.load(Ordering::Acquire) && ready(shared, state)
}
/// Whether a mutation runs the queue before itself: work is ready and the
/// file has little room to grow. What a deferred job left counts too, since
/// the space is needed now. A space observation that fails counts as room:
/// the mutation then reports its own outcome.
fn short(shared: &Shared, state: &State) -> bool {
    ready(shared, state)
        && state
            .db
            .as_deref()
            .is_some_and(|db| db.space_below(ROOM_FLOOR).unwrap_or(false))
}
/// Before a mutation on a nearly full device: steps, one per hold, while
/// space is short, so the pages a truncate or unlink left queued are reused
/// before the write that follows needs new ones. The mutation has not run, so
/// nothing is replayed. With room to grow this costs one space observation
/// while a queue waits, and nothing when none does.
pub fn make_room<'a>(
    shared: &'a Shared,
    mut state: MutexGuard<'a, State>,
) -> LockResult<MutexGuard<'a, State>> {
    while short(shared, &state) {
        let (progressed, disposals) = step_locked(&mut state);
        state.work.maintenance_caller_jobs = state.work.maintenance_caller_jobs.saturating_add(1);
        drop(state);
        drop(disposals);
        shared.changed.notify_all();
        state = shared.foreground(|| shared.state.lock())?;
        if !progressed {
            break;
        }
    }
    Ok(state)
}
/// Runs one step of a `due` Workspace. Returns whether it progressed, and the
/// detached reply allocations the caller drops after the lock. A failed step
/// is retained as the maintenance failure and never repeated.
pub fn step(state: &mut State) -> (bool, OpenDisposals) {
    let Some(db) = state.db.as_deref() else {
        return (false, OpenDisposals::default());
    };
    let start = Instant::now();
    #[cfg(feature = "daemon-fault")]
    super::fault::hit(super::fault::FaultPoint::StepBeforeMaintain);
    let sql = db.diagnostics();
    let allocation = db.allocation_work();
    let payload = db.payload_work();
    let step = catch_unwind(AssertUnwindSafe(|| db.maintain(state.cursor)));
    // False is exact: nothing is left that debt could stand for.
    let empty = !db.maintenance_pending();
    let sql = db.diagnostics().since(&sql);
    let allocation = db.allocation_work().since(allocation);
    let payload = db.payload_work().since(payload);
    #[cfg(feature = "daemon-fault")]
    super::fault::hit(super::fault::FaultPoint::StepAfterMaintain);
    let disposals = db.take_open_disposals();
    let mut work = JobWork {
        jobs: 1,
        hold_ns: elapsed(start),
        ..JobWork::default()
    };
    work.sql.accumulate(sql);
    work.allocation = allocation;
    work.payload = payload;
    state.record(ServiceClass::General, &work, true);
    let progressed = match step {
        Ok(Ok(Some(step))) => {
            state.cursor = step.cursor;
            // A row is matched like one small mutation, a payload step by at
            // least the bytes it dropped.
            let matched = step.work.rows.saturating_mul(OWED_FLOOR);
            state.owed = state
                .owed
                .saturating_sub(step.work.data_bytes.max(matched).max(OWED_FLOOR));
            state.work.maintenance_rows =
                state.work.maintenance_rows.saturating_add(step.work.rows);
            state.work.maintenance_data_bytes = state
                .work
                .maintenance_data_bytes
                .saturating_add(step.work.data_bytes);
            true
        }
        Ok(Ok(None)) => false,
        Ok(Err(cause)) => {
            state.maintenance_error = Some(Arc::new(cause));
            false
        }
        Err(panic) => {
            retain_panic(state, panic);
            false
        }
    };
    if empty {
        state.owed = 0;
    }
    (progressed, disposals)
}
fn step_locked(state: &mut State) -> (bool, OpenDisposals) {
    match catch_unwind(AssertUnwindSafe(|| step(state))) {
        Ok(outcome) => outcome,
        Err(_) => {
            if state.maintenance_error.is_none() {
                state.maintenance_error =
                    Some(Arc::new(OverlayError::Invalid("reclaim step panicked")));
            }
            (false, OpenDisposals::default())
        }
    }
}

/// Runs `body` under `shared.state` inside `catch_unwind` without releasing
/// the lock while unwinding, so `shared.state` is never observed poisoned.
fn guarded_step(
    shared: &Shared,
    foreground: bool,
    body: impl FnOnce(&mut State) -> (bool, OpenDisposals),
) -> bool {
    let lock = || match shared.state.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            shared.state.clear_poison();
            poisoned.into_inner()
        }
    };
    let mut state = if foreground {
        shared.foreground(lock)
    } else {
        lock()
    };
    let (keep_going, disposals) = match catch_unwind(AssertUnwindSafe(|| body(&mut state))) {
        Ok(outcome) => outcome,
        Err(_) => {
            if state.maintenance_error.is_none() {
                state.maintenance_error =
                    Some(Arc::new(OverlayError::Invalid("reclaim step panicked")));
            }
            (false, OpenDisposals::default())
        }
    };
    drop(state);
    drop(disposals);
    shared.changed.notify_all();
    keep_going
}
/// The reclaim thread's turn: one step, unless a caller waits for the lock.
/// Then it stands aside (`Shared::parked`) until that caller hands the
/// Workspace back, so it never holds a foreground job behind the queue
/// (#679). True to queue the Workspace again.
pub fn turn(shared: &Shared) -> bool {
    guarded_step(shared, false, |state| {
        if !due(shared, state) {
            return (false, OpenDisposals::default());
        }
        if shared.waiting.load(Ordering::Acquire) != 0 {
            shared.parked.store(true, Ordering::Release);
            return (false, OpenDisposals::default());
        }
        let (progressed, disposals) = step(state);
        let again = progressed && due(shared, state);
        (again, disposals)
    })
}
/// Charges a mutation that wrote `bytes` of payload, under its own hold.
/// Nothing is owed while nothing is due. True when the unmatched bytes pass
/// the limit: the caller then runs `assist` after the lock.
pub fn charge(shared: &Shared, state: &mut State, bytes: u64) -> bool {
    if !due(shared, state) {
        state.owed = 0;
        return false;
    }
    state.owed = state.owed.saturating_add(bytes.max(OWED_FLOOR));
    state.owed > OWED_LIMIT
}
/// A mutation's own share of a queue the reclaim thread has fallen behind
/// on: steps, one per hold, until what is owed is back within the limit, at
/// most `HELP_STEPS`. Its cost follows what mutations wrote, never how much
/// is queued.
pub fn assist(shared: &Arc<Shared>) {
    // The reclaim thread stands aside while this waits for the lock.
    let _back = HandBack(shared);
    for _ in 0..HELP_STEPS {
        if !guarded_step(shared, true, |state| {
            if state.owed <= OWED_LIMIT || !due(shared, state) {
                return (false, OpenDisposals::default());
            }
            let (_, disposals) = step(state);
            state.work.maintenance_caller_jobs =
                state.work.maintenance_caller_jobs.saturating_add(1);
            (true, disposals)
        }) {
            return;
        }
    }
}
