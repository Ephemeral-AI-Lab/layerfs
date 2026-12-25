//! Phase timing for SDK-traced observations.
//!
//! A traced request turns recording on for its own thread through a
//! [`Recording`] guard, which turns it off again on every exit, unwinding
//! included, so no later untraced request on that thread records. Product
//! roots call [`timed`]: untraced it is `Timing::disabled`, with no clocks or
//! nodes; traced it records and keeps the finished report for the reply.
//! Recording never changes an operation's result. A caller of a Store call
//! (the SDK in-process, or the daemon for a Workspace call) starts a
//! [`Recording`] around one operation to get its Commit and read phase reports.
use crate::store::SaveCounters;
use layerfs_persistence::SqlWork;
use layerfs_protocol::sdk::SdkValue;
use layerfs_storage::encoding::delta::select::DepthHistogram;
use layerfs_telemetry::timer::{
    waits::{self, WAITS, WAIT_NAMES},
    Active, NodeOutcome, Timing, TimingNode, TimingReport, TimingScope, MAX_NODES,
};
use std::{
    cell::{Cell, RefCell},
    marker::PhantomData,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

/// Most finished root reports one traced request keeps.
const REPORTS: usize = 16;
/// Most timing nodes one reply carries; the rest are counted as omitted.
const NODES: usize = 256;
/// Most nodes the phases of one root attach from the roots finished inside
/// them. Those trees grow with the changed files and the merged entries; the
/// rest of the recording is left for the phases that run after them.
const ATTACHED: usize = MAX_NODES - NODES;

/// Shortest wait reported as a `wait.*` node.
const WAIT_NODE: Duration = Duration::from_micros(50);

/// Traced requests running in this process.
static TRACED: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static RECORDING: Cell<bool> = const { Cell::new(false) };
    /// Wait already reported by a node on this thread, by kind.
    static ATTRIBUTED: Cell<[u64; WAITS]> = const { Cell::new([0; WAITS]) };
    static FINISHED: RefCell<Vec<TimingReport>> = const { RefCell::new(Vec::new()) };
    /// Nodes the phases of the running root may still attach.
    static ROOM: Cell<usize> = const { Cell::new(ATTACHED) };
    /// The caller's SQL counter reader, while it attributes SQL work to phases.
    static SQL_PROBE: RefCell<Option<SqlProbe>> = const { RefCell::new(None) };
    /// Each finished phase's SQL work, in finishing order.
    static PHASE_SQL: RefCell<Vec<(&'static str, SqlWork)>> = const { RefCell::new(Vec::new()) };
    /// The caller's phase boundary observer, while it marks phases.
    static PHASE_MARK: RefCell<Option<PhaseMark>> = const { RefCell::new(None) };
}

/// Told each phase's name at its start (`false`) and end (`true`), such as
/// a measurement that reads server-side statement counters per phase.
pub type PhaseMark = Box<dyn Fn(&'static str, bool)>;

/// While this thread records ([`Recording`]), every [`phase`] it runs calls
/// `mark` at its start and end, outside the phase's own SQL probe reads.
/// Marking never changes an operation's result. `None` stops it.
pub fn mark_phases(mark: Option<PhaseMark>) {
    PHASE_MARK.set(mark);
}

fn mark_phase(name: &'static str, end: bool) {
    PHASE_MARK.with_borrow(|mark| {
        if let Some(mark) = mark {
            mark(name, end);
        }
    });
}

/// Reads the counters a caller attributes to phases, such as its Store's
/// session totals.
pub type SqlProbe = Box<dyn Fn() -> SqlWork>;

/// While this thread records ([`Recording`]), every [`phase`] it runs reads
/// `probe` before and after and keeps the difference; [`phase_sql`] takes
/// them. Nested phases are each inclusive. The probe sees whatever its
/// counters count: a caller that reads session totals must keep other work
/// off those sessions to read one phase's cost. `None` stops attribution.
pub fn attribute_sql(probe: Option<SqlProbe>) {
    SQL_PROBE.set(probe);
    PHASE_SQL.with_borrow_mut(Vec::clear);
}

/// The SQL work of each phase finished since the last call, by phase name.
pub fn phase_sql() -> Vec<(&'static str, SqlWork)> {
    PHASE_SQL.with_borrow_mut(std::mem::take)
}

fn probe() -> Option<SqlWork> {
    SQL_PROBE.with_borrow(|probe| probe.as_ref().map(|probe| probe()))
}

/// Recording for one traced request on this thread, one at a time; dropping
/// it ends recording and discards what was not finished.
pub struct Recording {
    thread: PhantomData<*const ()>,
}
impl Recording {
    /// Starts recording this thread's timing roots.
    pub fn start() -> Self {
        FINISHED.with_borrow_mut(Vec::clear);
        RECORDING.set(true);
        TRACED.fetch_add(1, Ordering::Relaxed);
        Self {
            thread: PhantomData,
        }
    }
    /// The root reports finished while recording.
    pub fn finish(self) -> Vec<TimingReport> {
        FINISHED.with_borrow_mut(std::mem::take)
    }
}
impl Drop for Recording {
    fn drop(&mut self) {
        TRACED.fetch_sub(1, Ordering::Relaxed);
        RECORDING.set(false);
        FINISHED.with_borrow_mut(Vec::clear);
    }
}

/// This thread's wait totals when a timed span started.
struct WaitMark {
    totals: [u64; WAITS],
    attributed: [u64; WAITS],
}
impl WaitMark {
    fn now() -> Self {
        Self {
            totals: waits::totals(),
            attributed: ATTRIBUTED.get(),
        }
    }
    /// Reports below `scope` each kind of wait this span spent that no inner
    /// span reported, as one `wait.*` node.
    fn attach(self, scope: &TimingScope<'_, Active>) {
        let totals = waits::totals();
        let mut attributed = ATTRIBUTED.get();
        for kind in 0..WAITS {
            let inner = attributed[kind].wrapping_sub(self.attributed[kind]);
            let own = totals[kind]
                .wrapping_sub(self.totals[kind])
                .saturating_sub(inner);
            let own = Duration::from_nanos(own);
            if own >= WAIT_NODE {
                scope.attach(Some(TimingReport::from_root(TimingNode::new(
                    WAIT_NAMES[kind],
                    own,
                ))));
                attributed[kind] = attributed[kind].wrapping_add(own.as_nanos() as u64);
            }
        }
        ATTRIBUTED.set(attributed);
    }
}

/// True while this thread serves a traced request.
pub fn recording() -> bool {
    RECORDING.get()
}

/// True while any thread of this process serves a traced request. Kernel
/// requests run on their own threads, so the Workspace database measures its
/// statements by this and not by [`recording`].
pub fn traced() -> bool {
    TRACED.load(Ordering::Relaxed) != 0
}

/// One timing root: recorded only while this thread is traced.
pub fn timed<T, E>(
    name: &'static str,
    operation: impl FnOnce(&TimingScope<'_, Active>) -> Result<T, E>,
) -> Result<T, E> {
    if !recording() {
        return Timing::disabled(name, operation).0;
    }
    let (result, report) = Timing::record(name, |scope| {
        let mark = WaitMark::now();
        let outer = ROOM.replace(ATTACHED);
        let result = operation(scope);
        ROOM.set(outer);
        mark.attach(scope);
        result
    });
    FINISHED.with_borrow_mut(|finished| {
        if finished.len() < REPORTS {
            finished.push(report);
        }
    });
    result
}

/// `report` cut to the nodes the running root's phases may still attach, in
/// pre-order as a recording clips; `None`, which marks the phase incomplete,
/// when there are none left.
fn within_room(report: TimingReport) -> Option<TimingReport> {
    fn cut(node: &TimingNode, room: &mut usize) -> Option<TimingNode> {
        *room = room.checked_sub(1)?;
        let mut kept = TimingNode::new(node.name().to_owned(), node.elapsed())
            .with_outcome(node.outcome())
            .with_incomplete(node.is_incomplete());
        for child in node.children() {
            let Some(child) = cut(child, room) else {
                return Some(kept.with_incomplete(true));
            };
            kept.push_child(child);
        }
        Some(kept)
    }
    let mut room = ROOM.get();
    let kept = match room.checked_sub(report.node_count()) {
        Some(left) => {
            room = left;
            Some(report)
        }
        None => (report.root())
            .and_then(|root| cut(root, &mut room))
            .map(TimingReport::from_root),
    };
    ROOM.set(room);
    kept
}

/// One phase below `scope`. Roots finished inside it are attached beneath it,
/// at most [`ATTACHED`] nodes of them for all phases of one root.
pub fn phase<T, E>(
    scope: &TimingScope<'_, Active>,
    name: &'static str,
    operation: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    scope.child(name).run(|phase| {
        let mark = phase
            .is_recording()
            .then(|| (FINISHED.with_borrow(Vec::len), WaitMark::now()));
        // Attributed while the thread records, even past the timing tree's
        // node bound, which stops recording late phases of large Commits.
        let recorded = recording();
        if recorded {
            mark_phase(name, false);
        }
        let sql = recorded.then(probe).flatten();
        let result = operation();
        if let (Some(before), Some(after)) = (sql, sql.and_then(|_| probe())) {
            PHASE_SQL.with_borrow_mut(|done| done.push((name, after.since(&before))));
        }
        if recorded {
            mark_phase(name, true);
        }
        if let Some((mark, waited)) = mark {
            let inner =
                FINISHED.with_borrow_mut(|finished| finished.split_off(mark.min(finished.len())));
            inner
                .into_iter()
                .for_each(|report| phase.attach(within_room(report)));
            waited.attach(phase);
        }
        result
    })
}

/// Store SQL sessions' totals: the writer's, all readers' summed, and the
/// calling thread's on any session.
pub type SqlTotals = (Option<SqlWork>, Option<SqlWork>, SqlWork);

/// The call's SQL work: each session group's totals after the call minus
/// before it, which include concurrent calls on the same sessions, and
/// `call`, the work of the calling thread alone (#367). A session group
/// whose counters were unavailable at either end is left out.
pub fn sql(before: SqlTotals, after: SqlTotals) -> Option<SdkValue> {
    let difference = |before: Option<SqlWork>, after: Option<SqlWork>| {
        let (before, after) = (sql_values(&before?), sql_values(&after?));
        let delta: Vec<u64> = after
            .iter()
            .zip(before)
            .map(|(after, before)| after.saturating_sub(before))
            .collect();
        Some(named(&SQL_FIELDS, &delta))
    };
    let fields: Vec<_> = [
        ("writer", difference(before.0, after.0)),
        ("readers", difference(before.1, after.1)),
        ("call", difference(Some(before.2), Some(after.2))),
    ]
    .into_iter()
    .filter_map(|(name, value)| Some((name.to_owned(), value?)))
    .collect();
    Some(SdkValue::Map(fields))
}

/// One call's delta selection work: the Store's Save totals after it minus
/// before it, or None when the call finished no Save. Depth lists end at
/// their last nonzero slot; the last of 32 slots counts depth 31 and above.
pub fn delta(before: SaveCounters, after: SaveCounters) -> Option<SdkValue> {
    if before == after {
        return None;
    }
    let less = |after: u64, before: u64| SdkValue::Int(after.saturating_sub(before) as i64);
    let depths = |after: &DepthHistogram, before: &DepthHistogram| {
        let mut slots: Vec<u64> = after
            .iter()
            .zip(before)
            .map(|(after, before)| after.saturating_sub(*before))
            .collect();
        while slots.last() == Some(&0) {
            slots.pop();
        }
        SdkValue::List(slots.into_iter().map(|n| SdkValue::Int(n as i64)).collect())
    };
    let (a, b) = (&after.delta, &before.delta);
    let payload = SdkValue::map([
        ("prepared_full", less(a.prepared_full, b.prepared_full)),
        ("trials", less(a.trials, b.trials)),
        (
            "prefix_selected",
            less(a.prefix_selected, b.prefix_selected),
        ),
        ("full_losses", less(a.full_losses, b.full_losses)),
        ("no_candidate", less(a.no_candidate, b.no_candidate)),
        (
            "absent_candidates",
            less(a.absent_candidates, b.absent_candidates),
        ),
        (
            "ineligible_candidates",
            less(a.ineligible_candidates, b.ineligible_candidates),
        ),
        ("depth_capped", less(a.depth_capped, b.depth_capped)),
        ("work_exceeded", less(a.work_exceeded, b.work_exceeded)),
        (
            "whole_file_depths",
            depths(&a.whole_file_depths, &b.whole_file_depths),
        ),
        ("chunk_depths", depths(&a.chunk_depths, &b.chunk_depths)),
    ]);
    let (a, b) = (&after.pool, &before.pool);
    let metadata = SdkValue::map([
        ("leaves", less(a.leaves, b.leaves)),
        ("delta_leaves", less(a.delta_leaves, b.delta_leaves)),
        ("full_leaves", less(a.full_leaves, b.full_leaves)),
        ("trials", less(a.trials, b.trials)),
        ("depth_capped", less(a.depth_capped, b.depth_capped)),
        ("work_exceeded", less(a.work_exceeded, b.work_exceeded)),
        ("depths", depths(&a.depths, &b.depths)),
    ]);
    let mut fields = vec![
        ("payload".to_owned(), payload),
        ("metadata".to_owned(), metadata),
    ];
    // Only where there is one: a wrong count, which nothing is known to make
    // (layerfs#1477).
    let short = |saved: &SaveCounters| saved.delta.counted_short + saved.pool.counted_short;
    if short(&after) != short(&before) {
        fields.push((
            "counted_short".to_owned(),
            less(short(&after), short(&before)),
        ));
    }
    // Merge path naming (#352): merges, walk fallbacks, inodes named, the
    // distinct inodes climbed, recorded-binding reads and object read demands.
    let (a, b) = (&after.merge, &before.merge);
    if a != b {
        fields.push((
            "merge".to_owned(),
            SdkValue::map([
                ("merges", less(a.merges, b.merges)),
                ("fallbacks", less(a.fallbacks, b.fallbacks)),
                ("inodes", less(a.naming.inodes, b.naming.inodes)),
                ("climbed", less(a.naming.climbed, b.naming.climbed)),
                ("bindings", less(a.naming.bindings, b.naming.bindings)),
                ("reads", less(a.naming.reads, b.naming.reads)),
            ]),
        ));
    }
    Some(SdkValue::Map(fields))
}

/// The scalar `SqlWork` counters, in `SQL_FIELDS` order. Observation
/// sections 13 and 14 begin with the first `SQL_PHASED` of them, then the
/// phase pairs, then the rest (PostgreSQL wire counters).
pub fn sql_values(w: &SqlWork) -> [u64; 33] {
    [
        w.statements,
        w.vm_steps,
        w.fullscan_steps,
        w.sorts,
        w.autoindex_rows,
        w.reprepares,
        w.returned_rows,
        w.bound_bytes,
        w.statement_ns,
        w.commit_ns,
        w.transactions,
        w.write_transactions,
        w.write_commits,
        w.commits,
        w.read_snapshots,
        w.rollbacks,
        w.transaction_ns,
        w.read_snapshot_ns,
        w.sealed_inserts,
        w.sealed_body_bytes,
        w.blob_open_calls,
        w.blob_reopen_calls,
        w.blob_read_calls,
        w.blob_requested_bytes,
        w.blob_read_bytes,
        w.blob_read_ns,
        w.blob_close_calls,
        w.round_trips,
        w.prepares,
        w.connects,
        w.returned_bytes,
        w.connect_ns,
        w.probe_connects,
    ]
}

/// How many `sql_values` precede the phase pairs in observation rows.
pub const SQL_PHASED: usize = 27;

pub fn named(names: &[&str], values: &[u64]) -> SdkValue {
    SdkValue::Map(
        names
            .iter()
            .zip(values)
            .map(|(name, value)| ((*name).to_owned(), SdkValue::Int(*value as i64)))
            .collect(),
    )
}

/// Pre-order nodes `[name, parent, microseconds, outcome, incomplete]`;
/// parent is the index of an earlier node, -1 for a root. Over the bound the
/// shallowest levels are kept whole and the next level is filled in
/// pre-order, so top-level phases are never dropped for deep detail; the
/// rest is counted as omitted.
pub fn timing(reports: &[TimingReport]) -> SdkValue {
    let roots: Vec<&TimingNode> = reports.iter().filter_map(TimingReport::root).collect();
    let mut levels = Vec::new();
    roots.iter().for_each(|root| count(root, 0, &mut levels));
    let (mut whole, mut kept) = (0, 0);
    while whole < levels.len() && kept + levels[whole] <= NODES {
        kept += levels[whole];
        whole += 1;
    }
    let mut budget = NODES - kept;
    let mut nodes = Vec::new();
    for root in roots {
        flatten(root, -1, 0, whole, &mut budget, &mut nodes);
    }
    let omitted = levels.iter().sum::<usize>() - nodes.len();
    SdkValue::map([
        ("nodes", SdkValue::List(nodes)),
        ("omitted", SdkValue::Int(omitted as i64)),
    ])
}

fn count(node: &TimingNode, depth: usize, levels: &mut Vec<usize>) {
    if levels.len() == depth {
        levels.push(0);
    }
    levels[depth] += 1;
    node.children()
        .iter()
        .for_each(|child| count(child, depth + 1, levels));
}

/// Emits `node` and its kept descendants: every level above `whole`, and
/// `budget` nodes of level `whole`.
fn flatten(
    node: &TimingNode,
    parent: i64,
    depth: usize,
    whole: usize,
    budget: &mut usize,
    nodes: &mut Vec<SdkValue>,
) {
    if depth > whole || (depth == whole && *budget == 0) {
        return;
    }
    if depth == whole {
        *budget -= 1;
    }
    let index = nodes.len() as i64;
    let outcome = match node.outcome() {
        NodeOutcome::Ok => "ok",
        NodeOutcome::Error => "error",
        NodeOutcome::Unknown => "unknown",
    };
    nodes.push(SdkValue::List(vec![
        SdkValue::text(node.name()),
        SdkValue::Int(parent),
        SdkValue::Int(i64::try_from(node.elapsed().as_micros()).unwrap_or(i64::MAX)),
        SdkValue::text(outcome),
        SdkValue::Bool(node.is_incomplete()),
    ]));
    for child in node.children() {
        flatten(child, index, depth + 1, whole, budget, nodes);
    }
}

/// The scalar Store SQL work counters, `SqlWork` names.
pub const SQL_FIELDS: [&str; 33] = [
    "statements",
    "vm_steps",
    "fullscan_steps",
    "sorts",
    "autoindex_rows",
    "reprepares",
    "returned_rows",
    "bound_bytes",
    "statement_ns",
    "commit_ns",
    "transactions",
    "write_transactions",
    "write_commits",
    "commits",
    "read_snapshots",
    "rollbacks",
    "transaction_ns",
    "read_snapshot_ns",
    "sealed_inserts",
    "sealed_body_bytes",
    "blob_open_calls",
    "blob_reopen_calls",
    "blob_read_calls",
    "blob_requested_bytes",
    "blob_read_bytes",
    "blob_read_ns",
    "blob_close_calls",
    "round_trips",
    "prepares",
    "connects",
    "returned_bytes",
    "connect_ns",
    "probe_connects",
];
