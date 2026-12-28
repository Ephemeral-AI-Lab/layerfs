//! `store.compact`: one Store's §7 (SQLite) or §8 (PostgreSQL) rebuild, run
//! in this process.
//!
//! The run is recorded as the Store's `op` (name `store.compact`) so every
//! client reads the Store as `busy` while it runs (call surface 2.0): a
//! marker beside the run's own record, written once the Store is this
//! call's to compact, moved as each phase starts and dropped when the run
//! settled. A run that left its own record (its reply was lost, or a
//! residue stayed) keeps the marker with no owner (`uncertain: true`), and
//! a crash leaves the same; read-only calls read `ready` (compaction
//! residue only warns in `store.doctor`), while the next call that takes the
//! record for an operation (or `store.compact`) settles it into `last_op`. The marker refuses
//! nothing: the Store's own admission decides what runs beside a
//! compaction, as before.
//!
//! The call takes the Store's lease, so a move or remove cannot start, and
//! closes the Store this process holds open: a call still running on it is
//! `Busy` in the GC vocabulary (§10 keeps `InUse` for non-GC calls), before
//! any effect. It then opens the Store's own session, runs
//! the §7 (SQLite) or §8 (PostgreSQL) compaction and answers the §11 report.
//! A SQLite Store on another machine compacts there (spec S6): the call sends
//! `{ store, store_record }` to that machine's worker ([`WORKER_OP`]), which
//! runs the same §7 path on the file under its own root ([`in_worker`]) while
//! this process keeps the Store's lease and its marker.
//! [Decision D5](https://github.com/Ephemeral-AI-Lab/layerfs-project/issues/42)
//! records the change from the earlier local-only refusal.
use crate::admin::host_worker::handoff::{self, Worker};
use crate::admin::open::args::OpenArgs;
use crate::admin::open::close::close;
use crate::admin::open::lease;
use crate::admin::record::identity;
use crate::admin::record::identity::Kind;
use crate::admin::record::intent;
use crate::admin::record::settle::{self, Settled};
use crate::admin::record::store::{self, StoreRecord, StoreRef};
use crate::admin::route::executor::{self, Executor};
use crate::backend::postgresql;
use crate::backend::sqlite::family::step_on;
use crate::backend::sqlite::step_request::StoreStep;
use layerfs_history::GcScopeKind;
use layerfs_home::disk::paths;
use layerfs_home::record::intent::Op;
use layerfs_home::record::settle::{Decision, Reach};
use layerfs_home::reply::events::{Events, PhaseUpdate};
use layerfs_home::reply::outcome::{failed, refused, stopped, with_fix, with_next, Outcome};
use layerfs_persistence::gc::metrics::{self, CompactRefusal};
use layerfs_persistence::{
    CompactFailpoint, CompactRequest, PersistenceConfig, SqliteHandles, SqlitePersistenceProfile,
};
use layerfs_persistence::{PostgresCompactError, PostgresHandles};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store_service::{history::gc_admission, lookup};
use std::path::Path;
use std::sync::atomic::AtomicBool;

/// The T-G65 crash harness's gate: the real `layerfs store compact` process it
/// starts carries this socket, and the SQLite engine stops at the failpoint
/// below instead of reporting an unknown outcome. Ordinary callers set
/// neither variable, so a run carries no failpoint.
const CRASH_GATE_ENV: &str = "LAYERFS_COMPACT_CRASH_GATE";
/// The stop point the crash harness names; honored only beside the gate.
const CRASH_FAILPOINT_ENV: &str = "LAYERFS_COMPACT_CRASH_FAILPOINT";

/// The failpoint the crash harness named, or `None` in every ordinary run.
///
/// A failpoint alone would stop the run in-process; the gate makes the stop
/// observable to the harness, which then `SIGKILL`s this process. Requiring
/// both keeps the hook inert for production callers and for builds without
/// the engine's Unix-socket gate.
#[cfg(unix)]
fn crash_failpoint() -> Option<CompactFailpoint> {
    std::env::var_os(CRASH_GATE_ENV)?;
    match std::env::var(CRASH_FAILPOINT_ENV).ok()?.as_str() {
        "BeforeSeal" => Some(CompactFailpoint::BeforeSeal),
        "AfterSeal" => Some(CompactFailpoint::AfterSeal),
        "BeforeLoad" => Some(CompactFailpoint::BeforeLoad),
        "AfterBuild" => Some(CompactFailpoint::AfterBuild),
        "DuringVerify" => Some(CompactFailpoint::DuringVerify),
        "BeforeInstall" => Some(CompactFailpoint::BeforeInstall),
        "DuringRename" => Some(CompactFailpoint::DuringRename),
        "AfterInstall" => Some(CompactFailpoint::AfterInstall),
        "DuringSettle" => Some(CompactFailpoint::DuringSettle),
        _ => None,
    }
}

/// No gate, no failpoint: a stop would hang the run in-process.
#[cfg(not(unix))]
fn crash_failpoint() -> Option<CompactFailpoint> {
    None
}

/// The run's marker in the Store's record, if one was written, and the
/// first failure to write it (S4).
struct Marker<'a> {
    home: &'a Path,
    store: &'a str,
    op: Option<Op>,
    failed: Option<SdkRefusal>,
}

impl<'a> Marker<'a> {
    /// A marker `op` written by the caller (`None`: none was).
    fn of(home: &'a Path, store: &'a str, op: Option<Op>) -> Self {
        Marker {
            home,
            store,
            op,
            failed: None,
        }
    }

    /// Records the compaction as the Store's `op`, its outcome unknown
    /// until the run settles (a crash leaves the run's own record). None is
    /// kept when a live process's operation is on the Store, or when the
    /// record cannot be written: the run goes on either way, the failure
    /// kept for its end.
    fn begin(home: &'a Path, store: &'a str) -> Self {
        let mut marker = Marker::of(home, store, None);
        let marked = intent::mark(home, store, intent::COMPACT, "mark", SdkValue::Null);
        marker.op = marker.note(marked).flatten().map(Op::as_uncertain);
        if let Some(op) = &marker.op {
            let written = intent::replace(home, store, op.id(), Some(op));
            marker.note(written);
        }
        marker
    }

    /// `result`'s value; its failure kept when it is the first.
    fn note<T>(&mut self, result: Result<T, SdkRefusal>) -> Option<T> {
        result
            .map_err(|failure| {
                self.failed.get_or_insert(failure);
            })
            .ok()
    }

    /// The run entered `phase` (`intent::advance` writes the record only
    /// when the phase changes, however many progress events it sends: D3).
    fn at(&mut self, phase: &str) {
        if let Some(mut op) = self.op.take() {
            let written = intent::advance(self.home, self.store, &mut op, phase);
            self.op = Some(op);
            self.note(written);
        }
    }

    /// The run ended with `outcome` ([`Self::settle`]), answered with the
    /// first failure to write the marker beside it (S4, B6): a refusal's
    /// `detail.settle`. A report has no place for it (the marker is
    /// advisory: the run's own record decides), so it goes to `sweep.jsonl`.
    fn end(mut self, left: bool, clear_leftover: bool, outcome: Outcome) -> Outcome {
        self.settle(left, clear_leftover, &outcome);
        let Some(failure) = self.failed else {
            return outcome;
        };
        match outcome {
            Err(refusal) => Err(intent::beside(refusal, intent::Beside::Settle, &failure)),
            Ok(report) => {
                let record = paths::store_record(self.home, self.store);
                let message = format!("store.compact's marker: {}", failure.message);
                layerfs_home::disk::log_swept(self.home, "store_op", &record, &Err(message));
                Ok(report)
            }
        }
    }

    /// The marker goes when the run settled (`left` false), and stays,
    /// uncertain (`intent::leave`), when the run's own record may still
    /// carry residue; `clear_leftover` removes any `compaction` residue
    /// once confirmed absent.
    fn settle(&mut self, left: bool, clear_leftover: bool, outcome: &Outcome) {
        let remove_compaction = |record: StoreRecord| {
            if clear_leftover {
                settle::remove_kind(record, settle::Kind::Compaction)
            } else {
                record
            }
        };
        if let Some(op) = self.op.clone() {
            let (home, store, op) = (self.home, self.store, &op);
            let ended = match outcome {
                Ok(_) if !left => intent::finish_with(home, store, op, remove_compaction),
                Ok(_) => intent::leave(home, store, op, "the compaction left a residue"),
                Err(refusal) => {
                    let stopped = refusal.code == "Stopped";
                    let uncertain = left && refusal.code != "Busy" && !stopped;
                    intent::end_refusal(
                        home,
                        store,
                        op,
                        refusal,
                        uncertain,
                        None,
                        |next, settled| {
                            if stopped && left {
                                let on = next.machine().unwrap_or_else(|_| "postgresql".to_owned());
                                settle::add_leftover(
                                    next,
                                    settle::Leftover {
                                        kind: settle::Kind::Compaction,
                                        on,
                                        by: settled.id().to_owned(),
                                        at: settled.started_ms().unwrap_or(0),
                                    },
                                )
                            } else {
                                remove_compaction(next)
                            }
                        },
                    )
                }
            };
            self.note(ended);
            return;
        }
        let succeeded = outcome.is_ok() && !left;
        if !clear_leftover && !succeeded {
            return;
        }
        let written = (|| {
            let _store = store::lock(self.home, self.store)?;
            let current = StoreRecord::of(self.home, self.store)?;
            let mut next = current.clone();
            if succeeded {
                next = next.clear_last_op_for(intent::COMPACT);
            }
            next = remove_compaction(next);
            match next.to_record() != current.to_record() {
                true => next.write(self.home),
                false => Ok(()),
            }
        })();
        self.note(written);
    }
}

/// Decides an interrupted compaction `op` from `<store>.compact-op` or PG
/// `gc_op` without holding the Store lock, recording `Compaction` when
/// artifacts remain. A run the engine reports `busy` still runs (S3). On the
/// lease and mount paths ([`Reach::Records`]) only a Store whose calls run in
/// this process is read: a worker or a PostgreSQL server cannot tell there,
/// and the next write call settles it (D2).
pub(crate) fn settle(home: &Path, record: &StoreRecord, op: &Op, reach: Reach) -> settle::Decided {
    let store = record.name();
    let settled = |has_residue: bool, on: String, phase: Option<&str>| {
        let left = if has_residue {
            vec![settle::Leftover {
                kind: settle::Kind::Compaction,
                on,
                by: op.id().to_owned(),
                at: op.started_ms().unwrap_or(0),
            }]
        } else {
            Vec::new()
        };
        let record = match phase {
            Some(phase) => record.clone().with(
                layerfs_home::record::intent::FIELD,
                op.clone().at(phase).to_record().clone(),
            ),
            None => record.clone().without(layerfs_home::record::intent::FIELD),
        };
        Ok(Decision::Before(Settled {
            record,
            left,
            projects: None,
        }))
    };
    let cannot = |why: &str| Ok(Decision::CannotTell(settle::busy(store, op, why)));
    let running = || {
        Ok(Decision::Live(settle::busy(
            store,
            op,
            "the compaction still runs",
        )))
    };
    let store_ref = record.store_ref()?;
    match store_ref {
        StoreRef::Sqlite { machine, .. } => {
            let mut on = match executor::plan(home, store_ref) {
                Ok(on) => on,
                Err(refusal) => return Ok(Decision::CannotTell(refusal)),
            };
            if reach == Reach::Records && matches!(on, Executor::Worker(_)) {
                return cannot("its run is read on its machine's worker");
            }
            let status = match step_on(home, &mut on, store, StoreStep::CompactOp) {
                Ok(status) => status,
                Err(refusal) => return Ok(Decision::CannotTell(refusal)),
            };
            let phase = status
                .get_text("phase")
                .filter(|phase| layerfs_persistence::SQLITE_COMPACT_PHASES.contains(phase));
            match status.get_text("state") {
                Some("busy") => running(),
                Some("unresolved") => settled(true, machine.to_owned(), phase),
                _ => settled(false, machine.to_owned(), phase),
            }
        }
        StoreRef::Postgres { .. } => {
            if reach == Reach::Records {
                return cannot("its run is read on its PostgreSQL server");
            }
            let url = crate::admin::record::store::url(record)?;
            match layerfs_persistence::postgresql_compact_status(&url, postgresql::connect::SCHEMA)
            {
                Ok(None) => settled(false, "postgresql".to_owned(), None),
                Ok(Some(pg_op)) => {
                    let status = pg_op.status();
                    let phase = layerfs_persistence::POSTGRES_COMPACT_PHASES
                        .contains(&status.phase.as_str())
                        .then_some(status.phase.as_str());
                    match status.state {
                        "busy" => running(),
                        "unresolved" => settled(true, "postgresql".to_owned(), phase),
                        _ => settled(false, "postgresql".to_owned(), phase),
                    }
                }
                // the server's own error, never `Busy` (N10)
                Err(error) => Ok(Decision::CannotTell(unanswered(store, op, &error))),
            }
        }
    }
}

/// A dead compaction `op` of Store `store` whose PostgreSQL server could
/// not say how its run ended (N10): the server's error under its own code
/// (`Unavailable`, `Denied`, `Failed`), with the `op` as [`settle::busy`]
/// names it in its detail.
fn unanswered(
    store: &str,
    op: &Op,
    error: &layerfs_persistence::PostgresStatusError,
) -> SdkRefusal {
    use layerfs_persistence::PostgresStatusError as E;
    let code = match error {
        E::Unreachable(..) => "Unavailable",
        E::Denied(..) => "Denied",
        E::Failed(_) => "Failed",
    };
    let mut refusal = refused(
        code,
        format!(
            "Store {store}'s {} ({}, phase {}) cannot be settled: {error}",
            op.name(),
            op.id(),
            op.phase()
        ),
    );
    refusal.detail = settle::busy(store, op, "").detail;
    refusal
}

/// `store.compact(store)`: reclaim one Store's dead bytes, answering
/// the report ([`crate::admin::maintenance::compact_report::compact_report`]). Each phase is sent to
/// `events` as `{ phase, done, total }` — SQLite's `build` reports byte counts
/// while uncounted phases emit null counts — and written to the Store's `op`;
/// the run's own record, which a live read shows, is written by the run, not from here.
pub fn compact(home: &Path, events: &mut Events<'_>, store: &str) -> Outcome {
    compact_with(home, events, store, crate::users::LEASES)
}

/// [`compact`], its leftover cleanup checking `related` (C2): a delete on
/// another machine does not start while a Sandbox of one of the Store's
/// projects runs or another process holds it.
pub fn compact_with(
    home: &Path,
    events: &mut Events<'_>,
    store: &str,
    related: crate::Related,
) -> Outcome {
    if events.stopped() {
        let where_machine = crate::admin::record::store::sqlite_machine(home, store);
        return Err(stopped(Some("mark"), false, where_machine.as_deref()));
    }
    let home = home.to_path_buf();
    let stop_flag = events.stop().share();
    let where_machine = store::sqlite_machine(&home, store);
    let map_stop = |r: SdkRefusal| {
        if r.code == "Stopped" {
            intent::restopped(stopped(Some("mark"), false, where_machine.as_deref()), &r)
        } else {
            r
        }
    };
    handoff::recover_stoppable(&home, store, intent::COMPACT, None, Some(&stop_flag))
        .map_err(map_stop)
        .inspect_err(note_refusal)?;
    let caller = crate::admin::record::leftovers::Caller::before(related);
    crate::admin::record::leftovers::clean(&home, store, caller, Some(&stop_flag))
        .map_err(map_stop)
        .inspect_err(note_refusal)?;
    crate::data::project::export::sweep_dead_staging(&home, store, None);
    crate::data::project::record::settle::settle_store_projects(&home, store)
        .inspect_err(note_refusal)?;
    // Dead Store `op`s settle into `last_op` rather than refusing `Unresolved`;
    // a live conflict refuses `Busy`, and `note_refusal` only records bounded
    // refusal metrics without altering what is returned.
    let (_lease, record, fenced) = prepare_compaction(&home, store, Some(&stop_flag))
        .map_err(map_stop)
        .inspect_err(note_refusal)?;
    let planned = match record.store_ref()? {
        StoreRef::Postgres { .. } => return compact_postgresql(&record, &home, events, store),
        reference @ StoreRef::Sqlite { .. } => executor::plan(&home, reference),
    };
    let executor = match (planned, &fenced) {
        (Ok(executor), _) => executor,
        (Err(refusal), None) => return Err(refusal),
        (Err(refusal), Some((op, previous))) => {
            let restored =
                intent::replace(&home, store, op.id(), previous.as_ref()).map_err(|cause| {
                    op.end_in_process();
                    intent::unended(store, op, &cause)
                });
            return Err(intent::with_settle(refusal, restored));
        }
    };
    // The marker is this home's, whichever machine runs the rebuild: it is
    // written here, beside the caller's record, never under a worker's root.
    let mut marker = match fenced {
        Some((op, _)) => Marker::of(&home, store, Some(op)),
        None => Marker::begin(&home, store),
    };
    let (outcome, left, clear_leftover) = match executor {
        Executor::Local => {
            let outcome = compact_sqlite(
                &home,
                events,
                (store, IN_THIS_PROCESS),
                &record,
                &mut |phase| marker.at(phase),
                None,
            );
            // the run's own record beside the Store says whether it settled
            let path = paths::store_file(&home, store);
            let left = layerfs_persistence::compact_op_status(&path).is_some();
            (outcome, left, !left)
        }
        Executor::Worker(mut worker) => {
            if events.stopped() {
                let refusal = stopped(Some("mark"), false, record.sqlite_machine());
                return marker.end(false, false, Err(refusal));
            }
            // S6: the rebuild runs on the machine that holds the file. This
            // process keeps the Store's lease while the worker runs it, so a
            // move or remove cannot start; the worker's phases come back as
            // they are sent. A lost answer is `Unknown`, never resent: the
            // run's own op record lets the next compaction judge it (§9).
            let op_id = layerfs_protocol::sdk::hex(&gc_admission::op_id());
            let request = SdkValue::map([
                ("store", SdkValue::text(store)),
                ("store_record", record.to_record().clone()),
                ("op", SdkValue::text(&op_id)),
            ]);
            // A stop once the worker's first phase came back sends one
            // cancel from a detached thread bounded by `executor::READ`;
            // the run's answer still decides (C1).
            let stop = events.stop().share();
            let outcome = crate::admin::maintenance::upgrade::call_stoppable(
                &mut worker,
                (WORKER_OP, request),
                (&op_id, "compaction"),
                &stop,
                &mut |phase| marker.at(phase),
                &mut |event| events.event(event),
            );
            // the worker's record is not readable here: a lost answer, or a
            // run that reports a residue, leaves the outcome unresolved
            let left = match &outcome {
                Ok(report) => report.get_int("residue_bytes").unwrap_or(0) > 0,
                Err(refusal) => refusal.code == "Unknown",
            };
            let clear_leftover = outcome.is_ok() && !left;
            (outcome, left, clear_leftover)
        }
    };
    marker.end(left, clear_leftover, outcome)
}

type CompactFence = (Op, Option<Op>);

/// Pin the record and fence local cache admission in the same transaction.
/// A live host cache releases its exact lease behind the exclusive close phase.
fn prepare_compaction(
    home: &Path,
    name: &str,
    stop: Option<&AtomicBool>,
) -> Result<(lease::Lease, StoreRecord, Option<CompactFence>), SdkRefusal> {
    handoff::recover_stoppable(home, name, intent::COMPACT, None, stop)?;
    let initial = StoreRecord::of(home, name)?;
    let worker = handoff::observe(home, &initial);
    let (lease, record, op, previous, close_worker) = {
        let _store = store::lock_stoppable(home, name, stop)?;
        let record = StoreRecord::of(home, name)?;
        record.admit_machine(home)?;
        record.unblocked()?;
        if !handoff::local(home, &record)? {
            return Ok((lease::claim_unblocked_locked(home, name)?, record, None));
        }
        let previous = record.op();
        if previous
            .as_ref()
            .is_some_and(|op| op.standing() == layerfs_home::record::intent::Standing::Running)
        {
            record.unheld()?;
        }
        let verified = Worker::holder(worker.as_ref(), home, name, &record)?;
        let unmatched = lease::unmatched_host_workers(home, name, verified)?;
        if !unmatched.is_empty() {
            let pids = unmatched
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            let error = refused(
                "InUse",
                format!(
                    "Store {name} has a host worker lease that could not be verified (pids {pids})"
                ),
            );
            let pids = unmatched
                .into_iter()
                .map(|pid| SdkValue::Int(i64::from(pid)))
                .collect();
            return Err(layerfs_home::reply::outcome::with_next(
                error,
                "worker_pids",
                SdkValue::List(pids),
            ));
        }
        let lease = lease::claim_unblocked_locked(home, name)?;
        let op = Op::begin(intent::COMPACT, "mark", SdkValue::Null)?.as_uncertain();
        let close_worker = worker.as_ref().filter(|_| verified.is_some());
        let fenced = close_worker.map_or_else(|| op.clone(), |worker| worker.fence(&op));
        let record = record.with(
            layerfs_home::record::intent::FIELD,
            fenced.to_record().clone(),
        );
        record.write(home)?;
        (lease, record, op, previous, close_worker)
    };
    handoff::finish_stoppable(home, name, &op, close_worker, None, previous.as_ref(), stop)?;
    Ok((lease, record, Some((op, previous))))
}

/// The worker operation that compacts a sqlite Store on its machine.
pub const WORKER_OP: &str = "store.compact";

/// Whether the process a compaction record names still runs on this machine.
/// The kernel start time and boot id, when recorded, keep a reused id from
/// passing as the owner.
pub fn owner_alive(op: &layerfs_persistence::CompactOpStatus) -> bool {
    let Some(pid) = op.owner_pid else {
        return false;
    };
    layerfs_home::record::process::alive_as(pid, op.owner_pid_start, op.owner_pid_boot)
}

/// The run `<store>.compact-op` beside Store file `file` records, as
/// [`crate::admin::maintenance::compact_report::compact_status`] projects it (`state` `busy` while it is
/// live on this machine, else `unresolved`); `None` when there is none. It
/// reads that record only, never the Store or an artifact.
pub fn recorded_run(file: &Path) -> Option<SdkValue> {
    let op = layerfs_persistence::compact_op_status(file)?;
    Some(crate::admin::maintenance::compact_report::compact_status(
        &op.status(owner_alive(&op)),
    ))
}

/// Refuses `Busy` while `<store>.compact-op` beside Store file `file`
/// names a run that is live on this machine (its owner runs and it has not
/// returned). The refusal carries the run as `op`, `{ name: compact, phase,
/// started_at }`. A step that reads, replaces or deletes the file (a move's
/// or remove's) asks this first: after a lost reply the caller's lease is
/// gone, so only the record the run keeps beside the file can stop it.
pub fn refuse_while_running(file: &Path, store: &str) -> Result<(), SdkRefusal> {
    let Some((phase, op)) = live_run(file) else {
        return Ok(());
    };
    let refusal = refused(
        "Busy",
        format!(
            "Store {store} is being compacted on this machine (phase {phase}); it can be moved \
             or removed once that run ends"
        ),
    );
    Err(layerfs_home::reply::outcome::with_next(refusal, "op", op))
}

/// The run `<store>.compact-op` beside Store file `file` names, while it is
/// live on this machine: its phase and the `op` a refusal names it by,
/// `{ name: compact, phase, started_at }`.
fn live_run(file: &Path) -> Option<(String, SdkValue)> {
    let op = layerfs_persistence::compact_op_status(file)?;
    let status = op.status(owner_alive(&op));
    if status.state != "busy" {
        return None;
    }
    let op = intent::shown_as("compact", &status.phase, Some(status.started));
    Some((status.phase, op))
}

/// A `Busy` refusal of a run, naming the run live beside Store file `file`
/// as its `op` when it names none yet.
fn naming_live_run(refusal: SdkRefusal, file: &Path) -> SdkRefusal {
    let named =
        (refusal.detail.get(layerfs_home::reply::outcome::NEXT)).and_then(|next| next.get("op"));
    if refusal.code != "Busy" || named.is_some() {
        return refusal;
    }
    match live_run(file) {
        Some((_, op)) => layerfs_home::reply::outcome::with_next(refusal, "op", op),
        None => refusal,
    }
}

/// The worker's side of `store.compact`: `{ store, store_record }`, the
/// Store file under the worker's `root` (the machine's data disk), never a
/// path the caller sends. The worker holds the Store's lease under its root
/// for the run, as `store.call` does while it keeps a Store open. An event
/// that cannot be written does not end the run (#177): a caller that went
/// away gets `Unknown`, and the run still finishes or aborts on its own terms.
pub fn in_worker(
    root: &Path,
    args: &SdkValue,
    events: &mut dyn FnMut(SdkValue) -> Result<(), SdkRefusal>,
) -> Outcome {
    let store = args
        .get_text("store")
        .ok_or_else(|| refused("InvalidInput", "store.compact names its Store"))?;
    layerfs_home::names::StoreName::parse(store)?;
    let fields = args
        .get("store_record")
        .cloned()
        .ok_or_else(|| refused("InvalidInput", "store.compact sends the Store's record"))?;
    let record = StoreRecord::from_record(store, fields);
    if !matches!(record.store_ref()?, StoreRef::Sqlite { .. }) {
        return Err(refused(
            "InvalidInput",
            format!("Store {store} is not a sqlite Store"),
        ));
    }
    // a Store whose file is not here is `NotFound`, before its lease
    // folder is made
    let file = paths::store_file(root, store);
    if !file.is_file() {
        return Err(refused(
            "NotFound",
            format!("no file of Store {store} is on this machine"),
        ));
    }
    let _lease = lease::hold_locked(root, store)?;
    let running = args
        .get_text("op")
        .map(crate::admin::maintenance::upgrade::Running::register)
        .transpose()?;
    let worker_stop = running.as_ref().map(|r| r.share());
    let mut sink = |event| {
        let _ = events(event);
    };
    let mut events = Events::new(&mut sink);
    // the caller's home keeps the marker; nothing is written beside it here
    compact_sqlite(
        root,
        &mut events,
        (store, ON_THAT_MACHINE),
        &record,
        &mut |_| {},
        worker_stop,
    )
}

/// Where a run's refusal says a call holds the Store: the caller's process,
/// or the machine whose worker runs it.
const IN_THIS_PROCESS: &str = "in this process";
const ON_THAT_MACHINE: &str = "on that machine";

/// The §7 SQLite path on Store file `store` under `home` (a home, or a
/// worker's root, `here` saying which to a refusal), its lease held by the
/// caller. `on_phase` hears each phase as it starts, before it is sent to
/// `events`. A `Busy` while another run is live names that run as `op`.
fn compact_sqlite(
    home: &Path,
    events: &mut Events<'_>,
    (store, here): (&str, &str),
    record: &StoreRecord,
    on_phase: &mut dyn FnMut(&str),
    worker_stop: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> Outcome {
    let stop = worker_stop.unwrap_or_else(|| events.stop().share());
    let where_machine = record.sqlite_machine();
    if stop.load(std::sync::atomic::Ordering::Acquire) {
        return Err(stopped(Some("mark"), false, where_machine));
    }
    let home = home.to_path_buf();
    let path = paths::store_file(&home, store);
    // A cached open in this process must end first. A call still running on
    // it keeps the Store open and is `Busy` in the GC vocabulary (§10 keeps
    // `InUse` for non-GC calls), naming the Store with no phase or op: no
    // operation holds it, a call does.
    if let Err(refusal) = close(&path) {
        let refusal = gc_refusal_at(store, refusal, here);
        note_refusal(&refusal);
        return Err(refusal);
    }
    let args = OpenArgs::in_root(&home, store, Some(record.to_record().clone()));
    let identity = identity::identity(&args)?;
    let (owner_pid_start, owner_pid_boot) = match layerfs_home::record::process::me() {
        Some((start, boot)) => (Some(start), Some(boot)),
        None => (None, None),
    };
    let op_id = gc_admission::op_id();
    let (owner_runtime, owner_boot) =
        gc_admission::owner_tokens(&format!("compact:{}", layerfs_protocol::sdk::hex(&op_id)));
    let failpoint = crash_failpoint();
    let receipt = events.run_phased_with(
        None,
        |tx| {
            let handles = SqliteHandles::open_writable(
                PersistenceConfig::sqlite(&path)
                    .with_sqlite_profile(SqlitePersistenceProfile::Normal),
                &identity.binding,
                identity.cursor_key,
            )
            .map_err(open_refusal)?;
            let mut last_phase = "mark".to_owned();
            handles
                .compact_observed_progress(
                    &CompactRequest {
                        op_id,
                        owner_pid: Some(std::process::id()),
                        owner_pid_start,
                        owner_pid_boot,
                        owner_runtime: Some(owner_runtime),
                        owner_boot: Some(owner_boot),
                        owner_live: Some(layerfs_home::record::process::recorded_owner_alive),
                        failpoint,
                        stop: Some(stop),
                        ..CompactRequest::default()
                    },
                    &mut |phase, bytes| {
                        if last_phase != phase {
                            last_phase.clear();
                            last_phase.push_str(phase);
                        }
                        let update = match bytes {
                            Some((done, total)) => PhaseUpdate::Bytes {
                                phase: phase.to_owned(),
                                done,
                                total: Some(total),
                            },
                            None => PhaseUpdate::Phase(phase.to_owned()),
                        };
                        let _ = tx.send(update);
                    },
                )
                .map_err(|error| {
                    if matches!(error, layerfs_history::HistoryError::Stopped) {
                        return stopped(Some(&last_phase), false, where_machine);
                    }
                    let refusal =
                        lookup::history_in(error, GcScopeKind::Store, store, None, Some(&op_id));
                    naming_live_run(refusal, &path)
                })
        },
        on_phase,
    )??;
    Ok(crate::admin::maintenance::compact_report::compact_report(
        store, &receipt,
    ))
}

/// The §8 PostgreSQL path: dial the Store's recorded URL, open its schema as
/// this home's authority, and run Phase M/A/B/C. The Store is usable at
/// G + 1 from the swap on; a lost reply is judged by the next call (§9).
///
/// The PostgreSQL engine is always built beside SQLite (#726).
fn compact_postgresql(
    record: &StoreRecord,
    home: &Path,
    events: &mut Events<'_>,
    store: &str,
) -> Outcome {
    let url = crate::admin::record::store::url(record)?;
    let id = identity::identity(&OpenArgs {
        home: Some(home.to_path_buf()),
        store: Some(store.to_owned()),
        store_record: Some(record.to_record().clone()),
        ..OpenArgs::default()
    })?;
    let Kind::Postgresql {
        schema,
        synchronous_commit,
    } = &id.kind
    else {
        return Err(refused(
            "Failed",
            format!("Store {store} is not a PostgreSQL Store"),
        ));
    };
    let selection = postgresql::open::selection(&url, schema, synchronous_commit);
    let mut marker = Marker::begin(home, store);
    if events.stopped() {
        let refusal = stopped(Some("mark"), false, None);
        return marker.end(false, false, Err(refusal));
    }
    let outcome: Outcome = (|| {
        let (owner_pid_start, owner_pid_boot) = match layerfs_home::record::process::me() {
            Some((start, boot)) => (Some(start), Some(boot)),
            None => (None, None),
        };
        let op_id = gc_admission::op_id();
        let (owner_runtime, owner_boot) =
            gc_admission::owner_tokens(&format!("compact:{}", layerfs_protocol::sdk::hex(&op_id)));
        let stop = events.stop().share();
        let receipt = events.run_phased_with(
            None,
            |tx| {
                let handles =
                    PostgresHandles::open_writable(&selection, &id.binding, id.cursor_key)
                        .map_err(open_refusal)?;
                let mut last_phase = "mark".to_owned();
                handles
                    .compact_with_release_status(
                        &CompactRequest {
                            op_id,
                            owner_pid: Some(std::process::id()),
                            owner_pid_start,
                            owner_pid_boot,
                            owner_runtime: Some(owner_runtime),
                            owner_boot: Some(owner_boot),
                            stop: Some(stop),
                            ..CompactRequest::default()
                        },
                        &mut |phase| {
                            if last_phase != phase {
                                last_phase.clear();
                                last_phase.push_str(phase);
                            }
                            let _ = tx.send(PhaseUpdate::Phase(phase.to_owned()));
                        },
                    )
                    .map_err(|error| match error {
                        PostgresCompactError::History(layerfs_history::HistoryError::Stopped) => {
                            stopped(Some(&last_phase), false, None)
                        }
                        PostgresCompactError::History(error) => {
                            lookup::history_in(error, GcScopeKind::Store, store, None, Some(&op_id))
                        }
                        PostgresCompactError::Release {
                            op_id,
                            generation,
                            error,
                        } => compact_release_refusal(store, &op_id, generation, &error),
                    })
            },
            &mut |phase| marker.at(phase),
        )??;
        Ok(crate::admin::maintenance::compact_report::compact_report(
            store, &receipt,
        ))
    })();
    // the Store's own `gc_op` row says whether the run settled; when the
    // server cannot say, only a lost reply leaves the outcome unknown
    let (left, clear_leftover) = match layerfs_persistence::postgresql_compact_status(&url, schema)
    {
        Ok(None) => (false, true),
        Ok(Some(op)) => (op.status().state == "unresolved", false),
        Err(error) => {
            let unread = refused("Unavailable", format!("its run could not be read: {error}"));
            marker.note::<()>(Err(unread));
            (
                matches!(&outcome, Err(refusal) if refusal.code == "Unknown"),
                false,
            )
        }
    };
    marker.end(left, clear_leftover, outcome)
}

/// The PostgreSQL result is known; only release is pending or uncertain.
fn compact_release_refusal(
    store: &str,
    op_id: &[u8; 16],
    generation: u64,
    error: &layerfs_history::error::HistoryError,
) -> SdkRefusal {
    let op = layerfs_protocol::sdk::hex(op_id);
    let message = format!(
        "Store {store} compaction {op} settled at generation {generation}, but intent release did not finish: {error}"
    );
    let refusal = if error.unknown() {
        let mut refusal = lookup::history_in(
            error.clone(),
            GcScopeKind::Store,
            store,
            Some("cleanup"),
            Some(op_id),
        );
        refusal.message = message;
        refusal
    } else {
        refused("Failed", message)
    };
    let refusal = with_next(
        refusal,
        "cleanup",
        SdkValue::map([
            ("phase", SdkValue::text("release")),
            ("op", SdkValue::text(op)),
            (
                "generation",
                SdkValue::Int(i64::try_from(generation).unwrap_or(i64::MAX)),
            ),
        ]),
    );
    with_fix(refusal, format!("layerfs store compact {store}"))
}

/// An open refusal before the run: a Store another writer holds is `Busy`, a
/// Store of an older schema version is `Unsupported` with the call that
/// clears it (as an open answers one, #1707), and everything else a failure
/// with its own text. Public for the crate's tests alone.
#[doc(hidden)]
pub fn open_refusal(error: layerfs_storage::port::PersistenceError) -> SdkRefusal {
    use layerfs_storage::port::PersistenceError;
    let refusal = match error {
        PersistenceError::Busy => refused("Busy", "the Store is held by another writer"),
        PersistenceError::Refused { status } => {
            match layerfs_persistence::outdated_store(&status) {
                Some(known) if known == status => refused(
                    "Unsupported",
                    format!("the Store refused the compaction: {status}"),
                ),
                _ => refused(
                    "Busy",
                    format!("the Store refused the compaction: {status}"),
                ),
            }
        }
        other => failed(crate::words::persistence(&other)),
    };
    note_refusal(&refusal);
    refusal
}

/// Counts bounded refusal metrics for calls that never reached a run; dead
/// Store `op`s settle into `last_op` instead of refusing `Unresolved`, and the
/// measured SQLite run records the refusals it produces itself.
fn note_refusal(refusal: &SdkRefusal) {
    match refusal.code.as_str() {
        "Busy" => metrics::record_refusal(CompactRefusal::Busy),
        "Unresolved" => metrics::record_refusal(CompactRefusal::Unresolved),
        _ => {}
    }
}

/// Maps the open cache's refusal into the GC vocabulary (§10): a call still
/// running on the Store in this process keeps it open and is `Busy`, naming
/// the Store as the entity with a null `phase` and `op` because no operation
/// holds it; everything else is returned unchanged. The cache's own `InUse`
/// stays for the non-GC calls (`store.move`, `store.remove`,
/// `store.disconnect`, `backup.restore`) that close it.
#[doc(hidden)]
pub fn gc_refusal(store: &str, refusal: SdkRefusal) -> SdkRefusal {
    gc_refusal_at(store, refusal, IN_THIS_PROCESS)
}

/// [`gc_refusal`], saying where the call that holds the Store runs: `here`
/// is "in this process" or, in a worker, "on that machine".
fn gc_refusal_at(store: &str, refusal: SdkRefusal, here: &str) -> SdkRefusal {
    if refusal.code != "InUse" {
        return refusal;
    }
    let mut busy = refused(
        "Busy",
        format!(
            "Store {store} is busy: a call is running on it {here}; retry \
             `store.compact` after that call ends"
        ),
    );
    busy.detail = SdkValue::map([
        (
            "entity",
            SdkValue::map([
                ("kind", SdkValue::text("store")),
                ("name", SdkValue::text(store)),
            ]),
        ),
        ("phase", SdkValue::Null),
        ("op", SdkValue::Null),
    ]);
    busy
}
