//! Bounded aggregate observations from actual SQLite executions.
use crate::{OverlayError, OverlayResult};
use rusqlite::{Connection, Statement, StatementStatus, ToSql};
use std::{
    cell::RefCell,
    ops::ControlFlow,
    time::{Duration, Instant},
};

/// Fixed statement families; aggregation never stores an input-sized trace.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(usize)]
pub enum StatementKind {
    Startup,
    Begin,
    Commit,
    Rollback,
    Inode,
    DirectoryEntry,
    Payload,
    Frontier,
    Capture,
    // Observation family 9 belonged to the retired notes table. Keep its
    // counters zero so existing decoders still identify the following rows.
    Explain = 10,
    Reclaim,
}
impl StatementKind {
    /// Observation slots, including the retired family.
    pub const COUNT: usize = Self::Reclaim as usize + 1;
}
/// Inclusive statement/check-out/binding/step/mapping observations.
/// Elapsed nanoseconds are diagnostic wall, not exclusive CPU or a latency gate.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct StatementWork {
    pub attempts: u64,
    pub executions: u64,
    pub rows_returned: u64,
    /// All changed rows, including any SQLite side effects.
    pub rows_changed: u64,
    /// Direct statement changes; excludes trigger side effects.
    pub direct_rows_changed: u64,
    /// BLOB column bytes returned by SQLite before row decoding. This counts
    /// delivered values, not SQLite internal copies or process residency.
    pub returned_blob_bytes: u64,
    /// Logical SQLite column delivery: BLOB/TEXT lengths, eight bytes per
    /// INTEGER/REAL, zero per NULL. Not VFS I/O or internal-copy attribution.
    pub returned_value_bytes: u64,
    pub vm_steps: u64,
    pub fullscan_steps: u64,
    pub sorts: u64,
    pub autoindex_rows: u64,
    pub reprepares: u64,
    pub bound_bytes: u64,
    /// SQL bytes supplied to statement checkout; repeated cached lookups count.
    pub sql_bytes: u64,
    /// Samples of SQLITE_STMTSTATUS_MEMUSED, taken only from statements
    /// prepared for one use. A statement retained in the connection's cache
    /// is not sampled. Not pager/process residency.
    pub statement_memory_samples: u64,
    /// Sum of approximate prepared-statement heap of those one-use statements.
    /// It excludes the retained statement cache; this is not resident allocation.
    pub statement_memory_sample_bytes: u64,
    pub elapsed_ns: u64,
}
/// Connection-scoped counters. Snapshot around one exclusive owner job for scope.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DatabaseWork {
    pub statements: [StatementWork; StatementKind::COUNT],
}

/// SQLite's counters of one statement that only a measured execution reads.
const COUNTERS: [StatementStatus; 5] = [
    StatementStatus::VmStep,
    StatementStatus::FullscanStep,
    StatementStatus::Sort,
    StatementStatus::AutoIndex,
    StatementStatus::RePrepare,
];

pub(crate) struct Query<'a> {
    pub sql: &'a str,
    pub params: &'a [&'a dyn ToSql],
    pub bound_bytes: u64,
    pub cached: bool,
    /// The most rows to step; the rest of a longer result is not read.
    pub rows: usize,
    /// Whether to take clocks, SQLite's other counters and value sizes beside
    /// the plain counts of attempts, executions, rows and supplied bytes.
    pub measured: bool,
    /// Called once after prepare and before execution when the prepared
    /// statement is not read-only. Its failure is this statement's failure.
    pub before_write: Option<&'a dyn Fn() -> OverlayResult<()>>,
}
pub(crate) fn query<T>(
    connection: &Connection,
    work: &RefCell<DatabaseWork>,
    kind: StatementKind,
    input: Query<'_>,
    mut decode: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> OverlayResult<Vec<T>> {
    query_until(connection, work, kind, input, |row| {
        decode(row).map(ControlFlow::Continue)
    })
}
/// [`query`] whose `decode` may break with the last row it wants: the rows
/// after it are not read.
pub(crate) fn query_until<T>(
    connection: &Connection,
    work: &RefCell<DatabaseWork>,
    kind: StatementKind,
    input: Query<'_>,
    mut decode: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<ControlFlow<T, T>>,
) -> OverlayResult<Vec<T>> {
    let mut rows = Vec::new();
    run(
        connection,
        work,
        kind,
        input,
        &mut |row| match decode(row)? {
            ControlFlow::Continue(value) => {
                rows.push(value);
                Ok(ControlFlow::Continue(()))
            }
            ControlFlow::Break(value) => {
                rows.push(value);
                Ok(ControlFlow::Break(()))
            }
        },
    )?;
    Ok(rows)
}
/// Runs and counts one statement. It is one function for all of them: only what
/// is done with a row belongs to the caller.
fn run(
    connection: &Connection,
    work: &RefCell<DatabaseWork>,
    kind: StatementKind,
    input: Query<'_>,
    row: &mut dyn FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<ControlFlow<()>>,
) -> OverlayResult<()> {
    let Query {
        sql,
        params,
        bound_bytes,
        cached,
        rows: most,
        measured,
        before_write,
    } = input;
    let start = measured.then(Instant::now);
    let mut observed = StatementWork {
        attempts: 1,
        bound_bytes,
        sql_bytes: sql.len() as u64,
        ..Default::default()
    };
    // Statements run by `before_write` record their own elapsed time.
    let mut nested = Duration::ZERO;
    let result = (|| {
        let mut plain;
        let mut retained;
        let statement = if cached {
            retained = connection.prepare_cached(sql)?;
            &mut *retained
        } else {
            plain = connection.prepare(sql)?;
            &mut plain
        };
        let writes = !statement.readonly();
        if let Some(before_write) = before_write.filter(|_| writes) {
            let entered = measured.then(Instant::now);
            let admitted = before_write();
            nested = entered.map_or(nested, |entered| entered.elapsed());
            admitted?;
        }
        if measured {
            // What this statement counted while nothing was measured.
            for counter in COUNTERS {
                statement.reset_status(counter);
            }
        }
        // A statement that only reads leaves SQLite's change counters alone.
        let before_changes = if writes {
            connection.total_changes()
        } else {
            0
        };
        let result: rusqlite::Result<()> = (|| {
            let mut rows = statement.query(params)?;
            while observed.rows_returned < most as u64 {
                let Some(next) = rows.next()? else {
                    break;
                };
                observed.rows_returned += 1;
                if measured {
                    observe_row(&mut observed, next)?;
                }
                if matches!(row(next)?, ControlFlow::Break(())) {
                    break;
                }
            }
            Ok(())
        })();
        // The statement returns to the cache at zero executions.
        observed.executions = take(statement, StatementStatus::Run);
        if measured {
            let [vm_steps, fullscan_steps, sorts, autoindex_rows, reprepares] =
                COUNTERS.map(|counter| take(statement, counter));
            observed.vm_steps = vm_steps;
            observed.fullscan_steps = fullscan_steps;
            observed.sorts = sorts;
            observed.autoindex_rows = autoindex_rows;
            observed.reprepares = reprepares;
        }
        if measured && !cached {
            // MemUsed walks the whole prepared program.
            observed.statement_memory_samples = 1;
            observed.statement_memory_sample_bytes =
                statement.get_status(StatementStatus::MemUsed).max(0) as u64;
        }
        if writes {
            observed.rows_changed = connection.total_changes().saturating_sub(before_changes);
        }
        if observed.rows_changed != 0 {
            observed.direct_rows_changed = connection.changes();
        }
        result.map_err(OverlayError::from)
    })();
    if let Some(start) = start {
        let elapsed = start.elapsed().saturating_sub(nested);
        observed.elapsed_ns = elapsed.as_nanos().min(u64::MAX as u128) as u64;
    }
    let family = &mut work.borrow_mut().statements[kind as usize];
    if measured {
        family.accumulate(observed);
    } else {
        family.count(&observed);
    }
    result
}
/// Reads one of SQLite's counters of a statement and sets it back to zero.
fn take(statement: &Statement<'_>, counter: StatementStatus) -> u64 {
    statement.reset_status(counter).max(0) as u64
}

impl StatementWork {
    /// Adds a statement that was not measured: its other fields are zero.
    fn count(&mut self, other: &Self) {
        self.attempts = self.attempts.saturating_add(other.attempts);
        self.executions = self.executions.saturating_add(other.executions);
        self.rows_returned = self.rows_returned.saturating_add(other.rows_returned);
        self.rows_changed = self.rows_changed.saturating_add(other.rows_changed);
        self.direct_rows_changed = self
            .direct_rows_changed
            .saturating_add(other.direct_rows_changed);
        self.bound_bytes = self.bound_bytes.saturating_add(other.bound_bytes);
        self.sql_bytes = self.sql_bytes.saturating_add(other.sql_bytes);
    }

    pub fn accumulate(&mut self, other: Self) {
        self.attempts = self.attempts.saturating_add(other.attempts);
        self.executions = self.executions.saturating_add(other.executions);
        self.rows_returned = self.rows_returned.saturating_add(other.rows_returned);
        self.rows_changed = self.rows_changed.saturating_add(other.rows_changed);
        self.direct_rows_changed = self
            .direct_rows_changed
            .saturating_add(other.direct_rows_changed);
        self.returned_blob_bytes = self
            .returned_blob_bytes
            .saturating_add(other.returned_blob_bytes);
        self.returned_value_bytes = self
            .returned_value_bytes
            .saturating_add(other.returned_value_bytes);
        self.vm_steps = self.vm_steps.saturating_add(other.vm_steps);
        self.fullscan_steps = self.fullscan_steps.saturating_add(other.fullscan_steps);
        self.sorts = self.sorts.saturating_add(other.sorts);
        self.autoindex_rows = self.autoindex_rows.saturating_add(other.autoindex_rows);
        self.reprepares = self.reprepares.saturating_add(other.reprepares);
        self.bound_bytes = self.bound_bytes.saturating_add(other.bound_bytes);
        self.sql_bytes = self.sql_bytes.saturating_add(other.sql_bytes);
        self.statement_memory_samples = self
            .statement_memory_samples
            .saturating_add(other.statement_memory_samples);
        self.statement_memory_sample_bytes = self
            .statement_memory_sample_bytes
            .saturating_add(other.statement_memory_sample_bytes);
        self.elapsed_ns = self.elapsed_ns.saturating_add(other.elapsed_ns);
    }
}

impl DatabaseWork {
    /// Aggregate all statement families from the same exclusive scope. Inclusive
    /// elapsed spans are observations, never an exclusive CPU decomposition.
    pub fn total(&self) -> StatementWork {
        let mut total = StatementWork::default();
        for family in self.statements {
            total.accumulate(family);
        }
        total
    }

    /// Work since an earlier connection snapshot. Counters saturate for
    /// observation rather than refusing a product operation.
    pub fn since(&self, before: &Self) -> Self {
        let mut delta = Self::default();
        for ((to, a), b) in delta
            .statements
            .iter_mut()
            .zip(&self.statements)
            .zip(&before.statements)
            // Every statement is an attempt of its family.
            .filter(|((_, a), b)| a.attempts != b.attempts)
        {
            *to = StatementWork {
                attempts: a.attempts.saturating_sub(b.attempts),
                executions: a.executions.saturating_sub(b.executions),
                rows_returned: a.rows_returned.saturating_sub(b.rows_returned),
                rows_changed: a.rows_changed.saturating_sub(b.rows_changed),
                direct_rows_changed: a.direct_rows_changed.saturating_sub(b.direct_rows_changed),
                returned_blob_bytes: a.returned_blob_bytes.saturating_sub(b.returned_blob_bytes),
                returned_value_bytes: a
                    .returned_value_bytes
                    .saturating_sub(b.returned_value_bytes),
                vm_steps: a.vm_steps.saturating_sub(b.vm_steps),
                fullscan_steps: a.fullscan_steps.saturating_sub(b.fullscan_steps),
                sorts: a.sorts.saturating_sub(b.sorts),
                autoindex_rows: a.autoindex_rows.saturating_sub(b.autoindex_rows),
                reprepares: a.reprepares.saturating_sub(b.reprepares),
                bound_bytes: a.bound_bytes.saturating_sub(b.bound_bytes),
                sql_bytes: a.sql_bytes.saturating_sub(b.sql_bytes),
                statement_memory_samples: a
                    .statement_memory_samples
                    .saturating_sub(b.statement_memory_samples),
                statement_memory_sample_bytes: a
                    .statement_memory_sample_bytes
                    .saturating_sub(b.statement_memory_sample_bytes),
                elapsed_ns: a.elapsed_ns.saturating_sub(b.elapsed_ns),
            };
        }
        delta
    }
    /// Adds an exclusive owner-job observation to a bounded aggregate.
    pub fn accumulate(&mut self, delta: Self) {
        for (to, from) in self.statements.iter_mut().zip(&delta.statements) {
            if from.attempts != 0 {
                to.accumulate(*from);
            }
        }
    }
    /// Adds the families that ran to `to` and counts them from zero again.
    pub(crate) fn move_to(&mut self, to: &mut Self) {
        for (from, to) in self.statements.iter_mut().zip(&mut to.statements) {
            if from.attempts != 0 {
                to.accumulate(std::mem::take(from));
            }
        }
    }
}

pub(crate) fn observe_row(
    work: &mut StatementWork,
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<()> {
    use rusqlite::types::ValueRef;
    for column in 0..row.as_ref().column_count() {
        let bytes = match row.get_ref(column)? {
            ValueRef::Blob(bytes) => {
                work.returned_blob_bytes =
                    work.returned_blob_bytes.saturating_add(bytes.len() as u64);
                bytes.len() as u64
            }
            ValueRef::Text(bytes) => bytes.len() as u64,
            ValueRef::Integer(_) | ValueRef::Real(_) => 8,
            ValueRef::Null => 0,
        };
        work.returned_value_bytes = work.returned_value_bytes.saturating_add(bytes);
    }
    Ok(())
}
