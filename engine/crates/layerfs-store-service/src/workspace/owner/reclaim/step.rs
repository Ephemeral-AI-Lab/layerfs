//! One bounded maintenance step under a held Workspace lock: the overlay's
//! own turn (at most one page of 14 payload cells or 64 rows) in its own
//! transaction, counted only in the maintenance totals.
use super::super::{
    jobs::retain_panic,
    state::{elapsed, Shared, State},
};
use crate::{JobWork, ServiceClass};
use layerfs_overlay::{OpenDisposals, Overlay, CELL_BYTES, RUN_BYTES, WRITE_WINDOW};
use std::{
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{atomic::Ordering, Arc},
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

/// Whether a step of this Workspace may run now: its connection serves, no
/// unmount holds it, no deferred job left the queue for later, no failure
/// stopped it and work may be ready.
pub fn due(shared: &Shared, state: &State) -> bool {
    !state.stopping
        && state.failure.is_none()
        && state.maintenance_error.is_none()
        && shared.held.load(Ordering::Acquire) == 0
        && !shared.deferred.load(Ordering::Acquire)
        && state
            .db
            .as_deref()
            .is_some_and(Overlay::maintenance_pending)
}
/// Runs one step of a `due` Workspace. Returns whether it progressed, and the
/// detached reply allocations the caller drops after the lock. A failed step
/// is retained as the maintenance failure and never repeated.
pub fn step(state: &mut State) -> (bool, OpenDisposals) {
    let Some(db) = state.db.as_deref() else {
        return (false, OpenDisposals::default());
    };
    let start = Instant::now();
    let sql = db.diagnostics();
    let allocation = db.allocation_work();
    let payload = db.payload_work();
    let step = catch_unwind(AssertUnwindSafe(|| db.maintain(state.cursor)));
    let sql = db.diagnostics().since(&sql);
    let allocation = db.allocation_work().since(allocation);
    let payload = db.payload_work().since(payload);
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
            state.owed = state
                .owed
                .saturating_sub(step.work.data_bytes.max(OWED_FLOOR));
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
    (progressed, disposals)
}
/// The reclaim thread's turn: one step, unless a caller waits for the lock.
/// Then it stands aside (`Shared::parked`) until that caller hands the
/// Workspace back, so it never holds a foreground job behind the queue
/// (#679). True to queue the Workspace again.
pub fn turn(shared: &Shared) -> bool {
    let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    if !due(shared, &state) {
        return false;
    }
    if shared.waiting.load(Ordering::Acquire) != 0 {
        shared.parked.store(true, Ordering::Release);
        return false;
    }
    let (progressed, disposals) = step(&mut state);
    let again = progressed && due(shared, &state);
    drop(state);
    drop(disposals);
    shared.changed.notify_all();
    again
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
pub fn assist(shared: &Shared) {
    for _ in 0..HELP_STEPS {
        let mut state =
            shared.foreground(|| shared.state.lock().unwrap_or_else(|e| e.into_inner()));
        if state.owed <= OWED_LIMIT || !due(shared, &state) {
            return;
        }
        let (_, disposals) = step(&mut state);
        state.work.maintenance_caller_jobs = state.work.maintenance_caller_jobs.saturating_add(1);
        drop(state);
        drop(disposals);
        shared.changed.notify_all();
    }
}
