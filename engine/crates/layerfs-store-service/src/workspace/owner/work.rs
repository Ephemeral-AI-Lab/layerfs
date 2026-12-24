//! Actual short jobs and storage work; no scheduling or memory-budget gauges:
//! a Workspace lock holder's totals ([`OwnerWork`]) and one short
//! operation's receipt ([`JobWork`]).
use super::state::elapsed;
use crate::ServiceClass;
use layerfs_overlay::{AllocationWork, Overlay, PayloadWork};
use std::time::Instant;

#[derive(Clone, Copy, Debug, Default)]
pub struct OwnerWork {
    pub sql_foreground: layerfs_overlay::DatabaseWork,
    pub sql_maintenance: layerfs_overlay::DatabaseWork,
    pub payload_foreground: layerfs_overlay::PayloadWork,
    pub payload_maintenance: layerfs_overlay::PayloadWork,
    pub allocation_foreground: layerfs_overlay::AllocationWork,
    pub allocation_maintenance: layerfs_overlay::AllocationWork,
    pub jobs: [u64; 3],
    pub lock_wait_ns: [u64; 3],
    pub hold_ns: [u64; 3],
    /// Holds of a Workspace lock that only read these counters: no SQL and
    /// no job of any class, so an observation never changes what it observes.
    pub observations: u64,
    /// Reply attempts: each validates its ticket and wakes a waiter under the
    /// Workspace lock, runs no SQL and is no job of any class.
    pub reply_attempts: u64,
    pub reply_hold_ns: u64,
    pub maintenance_jobs: u64,
    pub maintenance_rows: u64,
    pub closed_namespaces: u64,
    pub maintenance_data_bytes: u64,
    pub maintenance_ns: u64,
    /// The `maintenance_jobs` a mutation ran on its own thread because the
    /// reclaim thread had fallen behind; that thread ran the others.
    pub maintenance_caller_jobs: u64,
}
impl OwnerWork {
    /// One job of a class: what it waited for the lock and how long it held it.
    pub(super) fn job(&mut self, class: ServiceClass, wait_ns: u64, hold_ns: u64) {
        let class = class as usize;
        self.jobs[class] = self.jobs[class].saturating_add(1);
        self.lock_wait_ns[class] = self.lock_wait_ns[class].saturating_add(wait_ns);
        self.hold_ns[class] = self.hold_ns[class].saturating_add(hold_ns);
    }
    /// Adds a job's work to the foreground totals: what the connection counted
    /// is moved there, by way of the job's receipt when it has one.
    pub(super) fn foreground(&mut self, hold: &Hold, db: &Overlay, receipt: Option<&mut JobWork>) {
        match receipt {
            None => db.take_work(&mut self.sql_foreground),
            Some(receipt) => {
                db.take_work(&mut receipt.sql);
                self.sql_foreground.accumulate(receipt.sql);
            }
        }
        self.payload_foreground.accumulate(hold.payload);
        self.allocation_foreground.accumulate(hold.allocation);
    }
    /// Adds one maintenance step, which is no job of a class.
    pub(super) fn maintenance(&mut self, hold: &Hold, db: &Overlay) {
        self.maintenance_jobs = self.maintenance_jobs.saturating_add(1);
        self.maintenance_ns = self.maintenance_ns.saturating_add(hold.ns);
        db.take_work(&mut self.sql_maintenance);
        self.payload_maintenance.accumulate(hold.payload);
        self.allocation_maintenance.accumulate(hold.allocation);
    }
    pub fn accumulate(&mut self, next: &Self) {
        self.sql_foreground.accumulate(next.sql_foreground);
        self.sql_maintenance.accumulate(next.sql_maintenance);
        self.payload_foreground.accumulate(next.payload_foreground);
        self.payload_maintenance
            .accumulate(next.payload_maintenance);
        self.allocation_foreground
            .accumulate(next.allocation_foreground);
        self.allocation_maintenance
            .accumulate(next.allocation_maintenance);
        for index in 0..3 {
            self.jobs[index] = self.jobs[index].saturating_add(next.jobs[index]);
            self.lock_wait_ns[index] =
                self.lock_wait_ns[index].saturating_add(next.lock_wait_ns[index]);
            self.hold_ns[index] = self.hold_ns[index].saturating_add(next.hold_ns[index]);
        }
        self.observations = self.observations.saturating_add(next.observations);
        self.reply_attempts = self.reply_attempts.saturating_add(next.reply_attempts);
        self.reply_hold_ns = self.reply_hold_ns.saturating_add(next.reply_hold_ns);
        self.maintenance_jobs = self.maintenance_jobs.saturating_add(next.maintenance_jobs);
        self.maintenance_rows = self.maintenance_rows.saturating_add(next.maintenance_rows);
        self.closed_namespaces = self
            .closed_namespaces
            .saturating_add(next.closed_namespaces);
        self.maintenance_data_bytes = self
            .maintenance_data_bytes
            .saturating_add(next.maintenance_data_bytes);
        self.maintenance_ns = self.maintenance_ns.saturating_add(next.maintenance_ns);
        self.maintenance_caller_jobs = self
            .maintenance_caller_jobs
            .saturating_add(next.maintenance_caller_jobs);
    }
}

/// Exact storage deltas and elapsed lock work of one short operation.
#[derive(Debug, Default)]
pub struct JobWork {
    /// Actual connection jobs represented by this receipt (compositions sum them).
    pub jobs: u64,
    pub sql: layerfs_overlay::DatabaseWork,
    pub payload: layerfs_overlay::PayloadWork,
    pub allocation: layerfs_overlay::AllocationWork,
    pub lock_wait_ns: u64,
    pub hold_ns: u64,
}
impl JobWork {
    /// The receipt of one job; its statements follow with
    /// [`OwnerWork::foreground`].
    pub(super) fn one(wait_ns: u64, hold: &Hold) -> Self {
        Self {
            jobs: 1,
            payload: hold.payload,
            allocation: hold.allocation,
            lock_wait_ns: wait_ns,
            hold_ns: hold.ns,
            ..Self::default()
        }
    }
    pub(super) fn add(&mut self, next: &Self) {
        self.jobs += next.jobs;
        self.sql.accumulate(next.sql);
        self.payload.accumulate(next.payload);
        self.allocation.accumulate(next.allocation);
        self.lock_wait_ns = self.lock_wait_ns.saturating_add(next.lock_wait_ns);
        self.hold_ns = self.hold_ns.saturating_add(next.hold_ns);
    }
}

/// Work that runs on the connection now: when it began and what had been
/// counted by then beside statements, which the connection counts from zero
/// for every hold.
pub(super) struct Running {
    start: Instant,
    payload: PayloadWork,
    allocation: AllocationWork,
}
/// What one job or maintenance step did beside its statements.
pub(super) struct Hold {
    pub ns: u64,
    pub payload: PayloadWork,
    pub allocation: AllocationWork,
}
impl Running {
    pub fn begin(db: &Overlay) -> Self {
        let start = Instant::now();
        db.measure(crate::telemetry::traced());
        Self {
            start,
            payload: db.payload_work(),
            allocation: db.allocation_work(),
        }
    }
    pub fn end(&self, db: &Overlay) -> Hold {
        Hold {
            payload: db.payload_work().since(self.payload),
            allocation: db.allocation_work().since(self.allocation),
            ns: elapsed(self.start),
        }
    }
}
