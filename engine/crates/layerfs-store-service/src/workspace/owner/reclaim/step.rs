//! One bounded maintenance step under a held Workspace lock: the overlay's
//! own turn (at most one page of 64 KiB of payload or 64 rows, or one table of
//! at most 2 MiB that goes whole) in its own transaction, counted only in the
//! maintenance totals.
use super::super::{
    jobs::{retain_panic, OwnerError},
    state::{HandBack, Shared, State},
    work::Running,
};
use layerfs_overlay::{OpenDisposals, Overlay, OverlayError, CELL_BYTES, RUN_BYTES, WRITE_WINDOW};
use std::{
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{atomic::Ordering, Arc, LockResult, MutexGuard},
};

/// Mutation bytes that may stay unmatched before a mutation helps. It bounds
/// what writing can add on top of the queue while the thread gets no turn.
const OWED_LIMIT: u64 = 8 << 20;
/// The least a mutation is charged and a step is credited, so one step always
/// matches at least one mutation that wrote no or little payload.
const OWED_FLOOR: u64 = CELL_BYTES as u64;
/// The most steps one mutation runs. A step of a dense layer drops two runs,
/// so this is twice what matches the largest write.
const HELP_STEPS: usize = WRITE_WINDOW / RUN_BYTES;
/// While a queue waits and the file can grow by less than this, a mutation
/// runs the queue out first (`make_room`).
const ROOM_FLOOR: u64 = 64 << 20;

/// The connection a step of this Workspace can run on: it serves, no unmount
/// holds it and no failure stopped it.
fn serving<'a>(shared: &Shared, state: &'a State) -> Option<&'a Overlay> {
    let serves = !shared.stopping.load(Ordering::Acquire)
        && shared.broken.get().is_none()
        && state.no_space_maintenance.is_none()
        && shared.held.load(Ordering::Acquire) == 0;
    state
        .db
        .as_deref()
        .filter(|db| serves && !db.maintenance_held())
}
/// Whether a step may run now: work may be ready, and no deferred job left
/// the queue for later.
pub fn due(shared: &Shared, state: &State) -> bool {
    shared.runnable.load(Ordering::Acquire)
        && serving(shared, state).is_some_and(Overlay::maintenance_pending)
}
/// Before a capture: maintenance that stopped because the disk was full may
/// go on, since there may be room again and a capture can wait for nothing
/// else than its next step. That step was rolled back as a whole, so the
/// queue is what it was, and the reclaim thread takes the same item when the
/// capture hands the queue over. A capture asks once, before it waits: a step
/// refused again is retained again and ends the capture. It stays in an
/// engine that has broken since, or while an unmount holds the queue and no
/// step would run. Any other failure broke the Workspace.
pub fn ask_again(shared: &Shared, state: &mut State) {
    if !shared.stopping.load(Ordering::Acquire)
        && state.no_space_maintenance.is_some()
        && state.db.is_some()
        && shared.held.load(Ordering::Acquire) == 0
    {
        state.no_space_maintenance = None;
    }
}
/// Whether a mutation runs the queue before itself: work is ready and the
/// file has little room to grow. What a deferred job left counts too, and
/// what forgotten files still hold, since the space is needed now. A space
/// observation that fails counts as room: the mutation then reports its own
/// outcome.
fn short(shared: &Shared, state: &State) -> bool {
    serving(shared, state).is_some_and(|db| {
        (db.maintenance_pending() || db.releases_waiting())
            && db.space_below(ROOM_FLOOR).unwrap_or(false)
    })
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
        let (progressed, disposals) = step_locked(shared, &mut state);
        state.work.maintenance_caller_jobs = state.work.maintenance_caller_jobs.saturating_add(1);
        shared.leave(state);
        drop(disposals);
        state = shared.foreground(|| shared.state.lock())?;
        if !progressed {
            break;
        }
    }
    Ok(state)
}
/// Runs one step of a `due` Workspace. Returns whether it progressed, and the
/// detached reply allocations the caller drops after the lock. A failed step
/// breaks the Workspace, unless it was refused for lack of space: then no
/// step follows it until a capture asks again (`ask_again`).
pub fn step(shared: &Shared, state: &mut State) -> (bool, OpenDisposals) {
    let State {
        db: Some(db),
        work,
        cursor,
        ..
    } = &mut *state
    else {
        return (false, OpenDisposals::default());
    };
    #[cfg(feature = "daemon-fault")]
    super::fault::hit(super::fault::FaultPoint::StepBeforeMaintain);
    let running = Running::begin(db);
    let step = catch_unwind(AssertUnwindSafe(|| db.maintain(*cursor)));
    // False is exact: nothing is left that debt could stand for.
    let empty = !db.maintenance_pending();
    #[cfg(feature = "daemon-fault")]
    super::fault::hit(super::fault::FaultPoint::StepAfterMaintain);
    let disposals = db.take_open_disposals();
    work.maintenance(&running.end(db), db);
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
        Ok(Err(cause)) if cause.is_no_space() && !db.broken() => {
            state.no_space_maintenance = Some(Arc::new(cause));
            false
        }
        Ok(Err(cause)) => {
            shared.break_with(state, OwnerError::Overlay(cause));
            false
        }
        Err(panic) => {
            retain_panic(shared, state, panic);
            false
        }
    };
    if empty {
        state.owed = 0;
    }
    (progressed, disposals)
}
fn step_locked(shared: &Shared, state: &mut State) -> (bool, OpenDisposals) {
    match catch_unwind(AssertUnwindSafe(|| step(shared, state))) {
        Ok(outcome) => outcome,
        Err(_) => {
            stepping_panicked(shared, state);
            (false, OpenDisposals::default())
        }
    }
}
/// A panic outside the step's own guard breaks the Workspace.
pub(super) fn stepping_panicked(shared: &Shared, state: &mut State) {
    let cause = OverlayError::Invalid("reclaim step panicked");
    shared.break_with(state, OwnerError::Overlay(cause));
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
            stepping_panicked(shared, &mut state);
            (false, OpenDisposals::default())
        }
    };
    shared.leave(state);
    drop(disposals);
    keep_going
}
/// The reclaim thread's turn: one step, unless a caller waits for the lock.
/// A waiting foreground caller hands the turn back as it leaves. A
/// deferred release can cancel the handoff before the next turn starts.
pub fn turn(shared: &Shared) -> bool {
    guarded_step(shared, false, |state| {
        if shared.waiting.load(Ordering::Acquire) != 0 {
            return (false, OpenDisposals::default());
        }
        let (progressed, disposals) = if due(shared, state) {
            step(shared, state)
        } else {
            (false, OpenDisposals::default())
        };
        // A concurrent hold can end without this lock. Only clear the
        // handoff for conditions a later job must change under the lock.
        if state.no_space_maintenance.is_some()
            || !state
                .db
                .as_deref()
                .is_some_and(Overlay::maintenance_pending)
        {
            shared.runnable.store(false, Ordering::Release);
        }
        (progressed && due(shared, state), disposals)
    })
}
/// Count writes through a capture, but never assist until the last reader
/// lets go. A mutation on an idle queue starts with no debt.
pub fn charge(shared: &Shared, state: &mut State, bytes: u64) -> bool {
    let held = state.db.as_ref().is_some_and(|db| db.maintenance_held());
    if !held && !due(shared, state) {
        state.owed = 0;
        return false;
    }
    state.owed = state.owed.saturating_add(bytes.max(OWED_FLOOR));
    !held && state.owed > OWED_LIMIT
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
            let (_, disposals) = step(shared, state);
            state.work.maintenance_caller_jobs =
                state.work.maintenance_caller_jobs.saturating_add(1);
            (true, disposals)
        }) {
            return;
        }
    }
}
