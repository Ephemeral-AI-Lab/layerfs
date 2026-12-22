//! `store.upgrade` (#804): brings an older-format Store in place, in one
//! transaction, to the latest format this build writes. The conversion is
//! the engine's (`layerfs_persistence::upgrade`); this file records the
//! call and routes it.
//!
//! The call is the Store's exclusive operation (`intent::UPGRADE`):
//! written under the home lock and the Store's lock once the Store is idle
//! (`sqlite::family::begin`, `postgresql::family::begin`), once the settle
//! core has turned a gone process's upgrade into `last_op`. Past the locks it closes this
//! process's own open copy and takes the Store's lease, held for the whole
//! run, so a move, a remove or a disconnect is refused `InUse` even if a
//! read drops the operation. Each phase goes out as `{ progress: { phase,
//! done: null, total: null } }` as it starts and is written to the
//! operation ([`Follow`]): a free lock is always written (S2, B5), a held
//! one is waited for until a stop, except for the phase at the commit
//! point, whose write waits out its bound so the record names it whenever
//! the commit may have happened. A known outcome (upgraded, current, a refusal) drops the
//! operation, a cooperative stop settles it into `last_op`; an unknown one
//! (a lost reply) leaves it uncertain with no owner, at the phase the run
//! reached, and the next call that takes the Store's record settles it:
//! from the Store's format when it died at the commit point ([`settle`],
//! B4), into `last_op` `stopped` otherwise. An end that could not be
//! written is answered beside the outcome (S4, B6): a warning of an answer,
//! `detail.settle` of a refusal.
//!
//! Where it runs follows the Store's record, as compaction's: a sqlite
//! Store whose calls run here in this process; one on another machine in
//! that machine's worker ([`WORKER_OP`], [`in_worker`]), the worker being
//! of this build, with a cancel sent on a second connection
//! ([`CANCEL_OP`], [`call_stoppable`], which a worker compaction uses
//! too); a PostgreSQL Store from this process.
use crate::admin::host_worker::handoff;
use crate::admin::open::lease;
use crate::admin::record::intent;
use crate::admin::record::leftovers::{self, Caller, Kinds, When};
use crate::admin::record::settle::{Decided, Kind, Settled};
use crate::admin::record::store::{StoreRecord, StoreRef};
use crate::admin::route::executor::{self, Executor, Worker};
use crate::backend::sqlite::family;
use crate::Related;
use layerfs_home::disk::paths;
use layerfs_home::record::intent::Op;
use layerfs_home::record::settle::{Decision, Reach};
use layerfs_home::reply::events::{Events, PhaseUpdate};
use layerfs_home::reply::outcome::{refused, stopped, Outcome};
use layerfs_persistence::upgrade::{
    postgresql_format, sqlite_format, upgrade_postgresql, upgrade_sqlite, FormatStatus,
    UpgradeError, UpgradeReport, UpgradeRequest,
};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// The worker op that upgrades a sqlite Store on that machine:
/// `{ store, store_record, op }`; its phases go out as events.
pub const WORKER_OP: &str = "store.upgrade";
/// The worker op that cancels a running upgrade there: `{ op }`.
pub const CANCEL_OP: &str = "store.cancel";
/// The worker op that reads a sqlite Store's format there: `{ store }`.
pub const FORMAT_OP: &str = "store.format";
/// The formats this build writes, as `--version --json` shows them.
pub const FORMATS: [(&str, i64); 2] = [
    ("sqlite", layerfs_persistence::upgrade::SQLITE_LATEST),
    (
        "postgresql",
        layerfs_persistence::upgrade::POSTGRESQL_LATEST,
    ),
];

/// The message of a stopped upgrade.
pub const STOPPED: &str = "stopped before COMMIT; nothing changed";

/// The test harness's gate and stop point (as compaction's
/// `LAYERFS_COMPACT_CRASH_GATE`): the failpoint is honoured only beside the
/// gate, whose socket the engine signals before it blocks.
const CRASH_GATE_ENV: &str = "LAYERFS_UPGRADE_CRASH_GATE";
const CRASH_FAILPOINT_ENV: &str = "LAYERFS_UPGRADE_CRASH_FAILPOINT";

/// The failpoint the crash harness named, or `None` in every ordinary run.
fn crash_failpoint() -> Option<u32> {
    std::env::var_os(CRASH_GATE_ENV)?;
    std::env::var(CRASH_FAILPOINT_ENV).ok()?.parse().ok()
}

/// How often a worker run's watcher looks at the stop ([`call_stoppable`]).
const WATCH: Duration = Duration::from_millis(25);

/// `store.upgrade(store)`: answers `{ outcome, store, engine, format_before,
/// format_after, steps, warnings }`; the call's stop request is read until `commit`.
/// The Store's users are its leases ([`upgrade_with`] for a caller that knows
/// its Sandboxes).
pub fn upgrade(home: &Path, events: &mut Events<'_>, store: &str) -> Outcome {
    upgrade_with(home, events, store, crate::users::LEASES)
}

/// [`upgrade`], refused `InUse` by `related.store_idle` (a lease of another
/// process, a Sandbox of one of its projects) before anything runs.
pub fn upgrade_with(
    home: &Path,
    events: &mut Events<'_>,
    store: &str,
    related: Related,
) -> Outcome {
    layerfs_home::names::StoreName::parse(store)?;
    if events.stopped() {
        let where_machine = crate::admin::record::store::sqlite_machine(home, store);
        return Err(stopped(Some("check"), false, where_machine.as_deref()));
    }
    let stop_flag = events.stop().share();
    let initial_where = crate::admin::record::store::sqlite_machine(home, store);
    // read before the locks only to refuse early with nothing written: a
    // stopped machine is `Unavailable`, naming its start
    handoff::recover_stoppable(home, store, intent::UPGRADE, None, Some(&stop_flag))
        .map_err(|r| stop_as(initial_where.as_deref(), r))?;
    let seen = StoreRecord::of(home, store)?;
    let postgres = matches!(seen.store_ref()?, StoreRef::Postgres { .. });
    if let Executor::Worker(mut worker) = executor::plan(home, seen.store_ref()?)? {
        worker.ready()?;
    }
    // a staged Init copy goes after the run, on the upgraded Store
    let caller = Caller {
        kinds: Kinds::Except(Kind::InitStaged),
        ..Caller::before(related)
    };
    leftovers::clean(home, store, caller, Some(&stop_flag))
        .map_err(|r| stop_as(seen.sqlite_machine(), r))?;
    let seen = StoreRecord::of(home, store)?;
    let where_machine = seen.sqlite_machine().map(str::to_owned);
    let op = Op::begin(intent::UPGRADE, "check", SdkValue::Null)?;
    // the record as re-read under the locks decides everything after:
    // where the run goes, the URL and schema, the session closed
    let check = |record: &StoreRecord| record.unheld().map(|()| record.clone());
    let (record, worker) = if postgres {
        (
            crate::backend::postgresql::family::begin(home, store, &op, related, check)?,
            None,
        )
    } else {
        let worker = handoff::observe(home, &seen);
        family::begin_maintenance_stoppable(
            home,
            store,
            &op,
            related,
            worker,
            Some(&stop_flag),
            check,
        )
        .map_err(|r| stop_as(where_machine.as_deref(), r))?
    };
    handoff::finish_stoppable(
        home,
        store,
        &op,
        worker.as_ref(),
        Some(related),
        None,
        Some(&stop_flag),
    )
    .map_err(|r| stop_as(where_machine.as_deref(), r))?;
    let follow = Follow::from(&op, if postgres { "convert" } else { "commit" });
    let mut run = Run {
        home,
        store,
        op,
        follow,
        dispatched: false,
        settled: false,
    };
    let outcome = (|| {
        let store_ref = record.store_ref()?;
        let mut executor = executor::plan(home, store_ref)?;
        if let Executor::Worker(worker) = &mut executor {
            worker.ready()?;
        }
        let _lease = match store_ref {
            StoreRef::Postgres { .. } => {
                crate::backend::postgresql::family::settle(home, &record, related)?
            }
            StoreRef::Sqlite { .. } => {
                family::settle_stoppable(home, store, related, &run.op, Some(&stop_flag))
                    .map_err(|r| stop_as(where_machine.as_deref(), r))?
            }
        };
        let cancel = events.stop().share();
        match (store_ref, executor) {
            (StoreRef::Postgres { .. }, _) => run.postgresql(&record, events, &cancel),
            (StoreRef::Sqlite { .. }, Executor::Local) => {
                // the file here: a compaction live beside it is `Busy`; a
                // worker checks the file under its own root
                crate::admin::maintenance::compact::refuse_while_running(
                    &paths::store_file(home, store),
                    store,
                )?;
                run.local(events, &cancel, record.sqlite_machine())
            }
            (StoreRef::Sqlite { .. }, Executor::Worker(worker)) => {
                run.worker(worker, &record, events, &cancel)
            }
        }
    })();
    let answer = run.end(outcome)?;
    // the upgrade is done: what follows never replaces its answer (S2); a
    // failure goes among its warnings (S4)
    let caller = Caller {
        when: When::After,
        kinds: Kinds::InitStaged(None),
        ..Caller::before(related)
    };
    let cleaned = leftovers::clean(home, store, caller, None);
    crate::data::project::export::sweep_dead_staging(home, store, None);
    let projects = crate::data::project::record::settle::settle_store_projects(home, store);
    // a PostgreSQL Store connected while its format was older has no
    // project records yet: the upgraded schema now lists them
    let found = match postgres {
        true => crate::backend::postgresql::connect::record_projects(home, store).map(|_| ()),
        false => Ok(()),
    };
    Ok([cleaned, projects, found]
        .into_iter()
        .filter_map(|done| done.err())
        .fold(answer, |answer, failure| warned(answer, &failure.message)))
}

/// `answer` with `warning` added to its `warnings`.
fn warned(answer: SdkValue, warning: &str) -> SdkValue {
    let mut warnings = match answer.get("warnings") {
        Some(SdkValue::List(items)) => items.clone(),
        _ => Vec::new(),
    };
    warnings.push(SdkValue::text(warning));
    layerfs_home::disk::with_field(answer, "warnings", SdkValue::List(warnings))
}

fn stop_as(where_machine: Option<&str>, refusal: SdkRefusal) -> SdkRefusal {
    if refusal.code == "Stopped" {
        intent::restopped(stopped(Some("check"), false, where_machine), &refusal)
    } else {
        refusal
    }
}

/// One upgrade's operation in the Store's record.
struct Run<'a> {
    home: &'a Path,
    store: &'a str,
    op: Op,
    follow: Follow,
    dispatched: bool,
    settled: bool,
}

impl Drop for Run<'_> {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        if self.dispatched {
            let op = self.op.clone().at(&self.follow.reached);
            // a panic has no answer to carry it: `leave` logged a record it
            // could not write to log/uncertain.jsonl beside the op
            let _logged = intent::leave(
                self.home,
                self.store,
                &op,
                "store.upgrade panicked before the worker reply was read",
            );
        } else if let Err(failure) = family::replace_op(self.home, self.store, self.op.id(), None) {
            self.op.end_in_process();
            let message = format!(
                "store.upgrade panicked before its request went out and its op could not be dropped: {}",
                failure.message
            );
            self.op
                .log_uncertain(self.home, "store", self.store, &message);
        }
    }
}

impl Run<'_> {
    /// The run ended with `outcome`: an answer drops the operation; a
    /// refusal drops it, or settles a cooperative stop into `last_op`; an
    /// unknown outcome leaves it uncertain, with no owner, at the phase the
    /// run reached (N11), for the next call that takes the Store's record
    /// to settle before its own work. Answers `outcome` with what it could
    /// not write beside it (B6): a record left behind the run or an end not
    /// written among an answer's warnings, an end not written as a
    /// refusal's `detail.settle`.
    fn end(&mut self, outcome: Outcome) -> Outcome {
        self.settled = true;
        match outcome {
            Ok(answer) => {
                let ended = intent::finish(self.home, self.store, &self.op).err();
                let behind = self.follow.behind.as_deref();
                Ok(behind
                    .into_iter()
                    .chain(ended.as_ref().map(|failure| failure.message.as_str()))
                    .fold(answer, warned))
            }
            Err(refusal) => {
                let unknown = refusal.code == "Unknown";
                let op = match unknown {
                    true => self.op.clone().at(&self.follow.reached),
                    false => self.op.clone(),
                };
                let ended = intent::end_refusal(
                    self.home,
                    self.store,
                    &op,
                    &refusal,
                    unknown,
                    None,
                    |record, _| record,
                );
                Err(intent::with_settle(refusal, ended))
            }
        }
    }

    /// A sqlite Store whose calls run in this process.
    fn local(
        &mut self,
        events: &mut Events<'_>,
        cancel: &AtomicBool,
        where_machine: Option<&str>,
    ) -> Outcome {
        let path = paths::store_file(self.home, self.store);
        let request = UpgradeRequest {
            cancel,
            failpoint: crash_failpoint(),
        };
        let (home, store, op, follow) = (self.home, self.store, &mut self.op, &mut self.follow);
        let report = events.run_phased_with(
            None,
            |tx| {
                upgrade_sqlite(&path, &request, &mut |phase| {
                    let _ = tx.send(PhaseUpdate::Phase(phase.to_owned()));
                })
            },
            &mut |phase| follow.at(home, store, op, phase, cancel),
        )?;
        report
            .map(|report| answer(self.store, &report))
            .map_err(|error| refusal(error, &self.follow.reached, where_machine))
    }

    /// A PostgreSQL Store, from this process: its URL with its login and
    /// its schema.
    fn postgresql(
        &mut self,
        record: &StoreRecord,
        events: &mut Events<'_>,
        cancel: &AtomicBool,
    ) -> Outcome {
        let url = crate::admin::record::store::url(record)?;
        let schema = postgresql_schema(record)?;
        let request = UpgradeRequest {
            cancel,
            failpoint: None,
        };
        let (home, store, op, follow) = (self.home, self.store, &mut self.op, &mut self.follow);
        let report = events.run_phased_with(
            None,
            |tx| {
                upgrade_postgresql(&url, &schema, &request, &mut |phase| {
                    let _ = tx.send(PhaseUpdate::Phase(phase.to_owned()));
                })
            },
            &mut |phase| follow.at(home, store, op, phase, cancel),
        )?;
        report
            .map(|report| answer(self.store, &report))
            .map_err(|error| refusal(error, &self.follow.reached, None))
    }

    /// A sqlite Store on another machine: one worker request, its events
    /// passed on, stopped through [`call_stoppable`].
    fn worker(
        &mut self,
        mut worker: Worker,
        record: &StoreRecord,
        events: &mut Events<'_>,
        cancel: &AtomicBool,
    ) -> Outcome {
        if cancel.load(Ordering::SeqCst) {
            return Err(stopped(
                Some(self.op.phase()),
                false,
                record.sqlite_machine(),
            ));
        }
        let op = self.op.id().to_owned();
        let request = SdkValue::map([
            ("store", SdkValue::text(self.store)),
            ("store_record", record.to_record().clone()),
            ("op", SdkValue::text(&op)),
        ]);
        #[cfg(feature = "store-fault")]
        crate::admin::fault::hit(crate::admin::fault::FaultPoint::WorkerUpgrade);
        self.dispatched = true;
        let (home, store, run, follow) = (self.home, self.store, &mut self.op, &mut self.follow);
        call_stoppable(
            &mut worker,
            (WORKER_OP, request),
            (&op, "upgrade"),
            cancel,
            &mut |phase| follow.at(home, store, run, phase, cancel),
            &mut |event| events.event(event),
        )
    }
}

/// The phase an upgrade's run reached and the record following it (S2,
/// B5, N9). Each phase is written to the run's `op` as it starts. A free
/// lock is always written, so a stop requested meanwhile cannot freeze the
/// phase the record names while the engine goes on; a held lock is waited
/// for until the stop (N9: the engine reads the same stop at its next
/// check, so the run stops there and a stop is not held up for the whole
/// bound), except at `gate`, the commit point (`commit` of a sqlite Store,
/// `convert` of a PostgreSQL one), whose write waits out its bound, never
/// stopped: a kill past the commit point leaves the record naming it, and
/// the settle reads the Store's format there ([`settle`], B4). A write that
/// still fails leaves the record behind the run; a success says so among
/// its warnings, and an unknown outcome is left at the phase reached (N11).
struct Follow {
    reached: String,
    gate: &'static str,
    behind: Option<String>,
}

impl Follow {
    fn from(op: &Op, gate: &'static str) -> Self {
        Follow {
            reached: op.phase().to_owned(),
            gate,
            behind: None,
        }
    }

    /// The run entered `phase`: recorded in `op` on Store `store`, waking
    /// on `stop` before the commit point.
    fn at(&mut self, home: &Path, store: &str, op: &mut Op, phase: &str, stop: &AtomicBool) {
        self.reached = phase.to_owned();
        let written = match phase == self.gate {
            true => intent::advance(home, store, op, phase),
            false => intent::advance_following(home, store, op, phase, stop),
        };
        self.behind = written.err().map(|why| {
            format!(
                "the Store's record named phase {} while the upgrade ran {phase}: {}",
                op.phase(),
                why.message
            )
        });
    }
}

/// What a dead `store.upgrade` `op` on Store `record` decides (B4): a run
/// that died before its commit point (`commit` of a sqlite Store, `convert`
/// of a PostgreSQL one, whose writes are never stopped) changed nothing and
/// settles `stopped`. One that died at it may have committed, so the
/// Store's format decides: `current` or `newer` is the upgraded Store,
/// which settles as the run's success would (`After`: `op` and any earlier
/// `last_op` of an upgrade dropped, never `stopped`); `outdated` or
/// `unsupported` is the old one (`Before`). A format that cannot be read
/// (a header that does not read, a worker status that names neither) may
/// be either, so it cannot be told and keeps the `op` (S3, #373 review
/// F3). The header of a Store here is read on every reach; one on a
/// worker or a PostgreSQL server is read only by a write call
/// ([`Reach::Calls`]), and one it cannot reach keeps the `op` (S3).
pub(crate) fn settle(home: &Path, record: &StoreRecord, op: &Op, reach: Reach) -> Decided {
    let store = record.name();
    let by = |status: FormatStatus| match status {
        FormatStatus::Current | FormatStatus::Newer => Ok(Decision::After(Settled::kept(record))),
        FormatStatus::Outdated | FormatStatus::Unsupported => {
            Ok(Decision::Before(Settled::kept(record)))
        }
    };
    let cannot = |why: &str| {
        Ok(Decision::CannotTell(crate::admin::record::settle::busy(
            store, op, why,
        )))
    };
    let store_ref = record.store_ref()?;
    match store_ref {
        StoreRef::Postgres { .. } if op.phase() != "convert" => {
            Ok(Decision::Before(Settled::kept(record)))
        }
        StoreRef::Postgres { .. } if reach == Reach::Records => {
            cannot("its format is read on its PostgreSQL server")
        }
        StoreRef::Postgres { .. } => {
            let url = crate::admin::record::store::url(record)?;
            match postgresql_format(&url, &postgresql_schema(record)?) {
                Ok(format) => by(format.status),
                Err(error) => Ok(Decision::CannotTell(refusal(error, "convert", None))),
            }
        }
        StoreRef::Sqlite { .. } if op.phase() != "commit" => {
            Ok(Decision::Before(Settled::kept(record)))
        }
        StoreRef::Sqlite { .. } => match executor::plan(home, store_ref) {
            Ok(Executor::Local) => match sqlite_format(&paths::store_file(home, store)) {
                Ok(format) => by(format.status),
                Err(error) => cannot(
                    format!(
                        "its format could not be read: {}",
                        refusal(error, "commit", None).message
                    )
                    .as_str(),
                ),
            },
            Ok(Executor::Worker(_)) if reach == Reach::Records => {
                cannot("its format is read on its machine's worker")
            }
            Ok(Executor::Worker(mut worker)) => {
                let request = SdkValue::map([("store", SdkValue::text(store))]);
                match worker.read(FORMAT_OP, request, executor::READ) {
                    Ok(section) => match section.get_text("status") {
                        Some("current" | "newer") => by(FormatStatus::Current),
                        Some("outdated" | "unsupported") => by(FormatStatus::Outdated),
                        other => cannot(
                            format!(
                            "its machine's worker answered no format status it names ({other:?})"
                        )
                            .as_str(),
                        ),
                    },
                    Err(refusal) => Ok(Decision::CannotTell(refusal)),
                }
            }
            Err(refusal) => Ok(Decision::CannotTell(refusal)),
        },
    }
}

/// Runs worker operation `op` once with `request` on `worker`: a worker
/// upgrade or compaction (`what`), whose cancel flag the worker registers
/// under `id` ([`Running`]). `on_phase` hears each phase the worker sends
/// (not its keepalives) before `events` gets the event. While it runs a
/// watcher looks at `stop`; once it is set and a phase came back (so the
/// worker holds the run's flag), it wakes the cancel sender once. That
/// thread, admitted before the request and never joined, sends one
/// [`CANCEL_OP`] on a second connection, bounded by [`executor::READ`]: a
/// worker that never answers the cancel holds nothing of the call, and the
/// cancel is never resent (C1). The first connection keeps reading the
/// answer, which decides the outcome (`Unknown` when it is lost). The
/// watcher ends with the call, an unwinding one included. Either thread
/// the OS refuses answers `Unavailable` before the request is sent.
pub(crate) fn call_stoppable(
    worker: &mut Worker,
    (op, request): (&str, SdkValue),
    (id, what): (&str, &str),
    stop: &AtomicBool,
    on_phase: &mut dyn FnMut(&str),
    events: &mut dyn FnMut(SdkValue),
) -> Outcome {
    let not_started = |part: &str, error: std::io::Error| {
        refused(
            "Unavailable",
            format!(
                "the {what}'s cancel {part} did not start ({error}); no {what} request was sent"
            ),
        )
    };
    let (signal, signalled) = mpsc::channel::<()>();
    let mut canceller = worker.clone();
    let args = SdkValue::map([("op", SdkValue::text(id))]);
    std::thread::Builder::new()
        .name("layerfs-worker-cancel".into())
        .spawn(move || {
            if signalled.recv().is_ok() {
                // the run's answer on the first connection decides; a cancel
                // that fails or goes unanswered changes nothing of it
                let _ = canceller.read(CANCEL_OP, args, executor::READ);
            }
        })
        .map_err(|error| not_started("sender", error))?;
    let (begun, done) = (AtomicBool::new(false), AtomicBool::new(false));
    struct Ended<'a>(&'a AtomicBool);
    impl Drop for Ended<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    std::thread::scope(|scope| {
        // admitted before the request: without the watcher no cancel could
        // reach the sender, so one the OS refuses sends none
        std::thread::Builder::new()
            .name("layerfs-worker-cancel-watch".into())
            .spawn_scoped(scope, || loop {
                // `done` is read first: a stop raised before an unwinding
                // call ended the watcher is still sent
                let finished = done.load(Ordering::SeqCst);
                if begun.load(Ordering::SeqCst) && stop.load(Ordering::SeqCst) {
                    let _ = signal.send(());
                    return;
                }
                if finished {
                    return;
                }
                std::thread::sleep(WATCH);
            })
            .map_err(|error| not_started("watcher", error))?;
        let _ended = Ended(&done);
        worker.call(op, request, &mut |event| {
            let progress = event.get("progress");
            if progress.and_then(|p| p.get("alive_ms")).is_none() {
                if let Some(phase) = progress.and_then(|p| p.get_text("phase")) {
                    on_phase(phase);
                    begun.store(true, Ordering::SeqCst);
                }
            }
            events(event);
        })
    })
}

/// PostgreSQL Store `record`'s schema, from its record.
pub fn postgresql_schema(record: &StoreRecord) -> Result<String> {
    let schema = match record.store_ref()? {
        StoreRef::Postgres { server, .. } => server.schema.clone(),
        StoreRef::Sqlite { .. } => None,
    };
    schema.ok_or_else(|| {
        refused(
            "InvalidInput",
            format!("Store {} records no PostgreSQL schema", record.name()),
        )
    })
}

/// The answer of an upgrade of Store `store`.
fn answer(store: &str, report: &UpgradeReport) -> SdkValue {
    let texts = |items: &[String]| SdkValue::List(items.iter().map(SdkValue::text).collect());
    SdkValue::map([
        ("outcome", SdkValue::text(report.outcome.word())),
        ("store", SdkValue::text(store)),
        ("engine", SdkValue::text(report.engine)),
        ("format_before", SdkValue::Int(report.format_before)),
        ("format_after", SdkValue::Int(report.format_after)),
        ("steps", texts(&report.steps)),
        ("warnings", texts(&report.warnings)),
    ])
}

/// The engine's refusal under its code; a cooperative stop is `Stopped`,
/// and a server that did not answer is `Failed`, as before #1287.
fn refusal(error: UpgradeError, phase: &str, where_machine: Option<&str>) -> SdkRefusal {
    match error {
        UpgradeError::InUse(message) => refused("InUse", message),
        UpgradeError::Busy(message) => refused("Busy", message),
        UpgradeError::Unsupported(message) => refused("Unsupported", message),
        UpgradeError::Failed(message) | UpgradeError::Unreachable(message) => {
            refused("Failed", message)
        }
        UpgradeError::Stopped => stopped(Some(phase), false, where_machine),
        UpgradeError::Unknown(message) => refused("Unknown", message),
    }
}

/// The flags of the upgrades running in this worker, by op id.
static RUNNING: Mutex<BTreeMap<String, Arc<AtomicBool>>> = Mutex::new(BTreeMap::new());

/// One upgrade running in this worker: its cancel flag, registered under
/// its op id until it ends. Public for the worker's tests alone.
#[doc(hidden)]
pub struct Running {
    op: String,
    flag: Arc<AtomicBool>,
}

impl Running {
    /// Registers upgrade `op`; `Busy` when one of that id runs already.
    pub fn register(op: &str) -> Result<Self> {
        let mut running = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
        if running.contains_key(op) {
            return Err(refused(
                "Busy",
                format!("upgrade {op} is running on this machine"),
            ));
        }
        let flag = Arc::new(AtomicBool::new(false));
        running.insert(op.to_owned(), flag.clone());
        Ok(Running {
            op: op.to_owned(),
            flag,
        })
    }

    /// Its shared cancel flag.
    pub fn share(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.flag)
    }

    /// Its cancel flag.
    pub fn flag(&self) -> &AtomicBool {
        &self.flag
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut running = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
        running.remove(&self.op);
    }
}

/// The worker's side of `store.upgrade`: `{ store, store_record, op }`,
/// the Store file under the worker's `root`, never a path the caller
/// sends. It closes the worker's own open copy, is refused `InUse` while
/// another process holds the Store's lease under the root and `Busy`
/// while a compaction runs on it, then holds the lease for the run and
/// upgrades the file with a flag `store.cancel` sets. An event that cannot
/// be written does not end the run: a caller that went away gets
/// `Unknown`, and the run finishes or rolls back on its own terms.
pub fn in_worker(
    root: &Path,
    args: &SdkValue,
    events: &mut dyn FnMut(SdkValue) -> std::result::Result<(), SdkRefusal>,
) -> Outcome {
    let store = args
        .get_text("store")
        .ok_or_else(|| refused("InvalidInput", "store.upgrade names its Store"))?;
    layerfs_home::names::StoreName::parse(store)?;
    let op = args
        .get_text("op")
        .ok_or_else(|| refused("InvalidInput", "store.upgrade names its op"))?;
    let fields = args
        .get("store_record")
        .cloned()
        .ok_or_else(|| refused("InvalidInput", "store.upgrade sends the Store's record"))?;
    let record = StoreRecord::from_record(store, fields);
    if !matches!(record.store_ref()?, StoreRef::Sqlite { .. }) {
        return Err(refused(
            "InvalidInput",
            format!("Store {store} is not a sqlite Store"),
        ));
    }
    let file = paths::store_file(root, store);
    if !file.is_file() {
        return Err(refused(
            "NotFound",
            format!("no file of Store {store} is on this machine"),
        ));
    }
    crate::admin::open::close::close(&file)?;
    let holders = lease::holders(root, store)?;
    if !holders.is_empty() || lease::held_here(root, store) {
        let mut pids: Vec<String> = holders.iter().map(u32::to_string).collect();
        if pids.is_empty() {
            pids.push(std::process::id().to_string());
        }
        return Err(refused(
            "InUse",
            format!(
                "Store {store} is open on that machine in process(es) {}",
                pids.join(", ")
            ),
        ));
    }
    crate::admin::maintenance::compact::refuse_while_running(&file, store)?;
    let _lease = lease::hold_locked(root, store)?;
    let running = Running::register(op)?;
    let mut sink = |event| {
        let _ = events(event);
    };
    let mut events = Events::new(&mut sink);
    let request = UpgradeRequest {
        cancel: running.flag(),
        failpoint: crash_failpoint(),
    };
    let (report, current_phase) = events.run_phased(None, |tx| {
        let mut current_phase = String::from("check");
        let report = upgrade_sqlite(&file, &request, &mut |phase| {
            current_phase.clear();
            current_phase.push_str(phase);
            let _ = tx.send(PhaseUpdate::Phase(phase.to_owned()));
        });
        (report, current_phase)
    })?;
    let where_machine = record.sqlite_machine().map(str::to_owned);
    report
        .map(|report| answer(store, &report))
        .map_err(|error| refusal(error, &current_phase, where_machine.as_deref()))
}

/// The worker's `store.cancel { op }`: sets the running upgrade's flag and
/// answers `{}`; `NotFound` when no upgrade of that id runs here (it ended,
/// or never began).
pub fn cancel_in_worker(args: &SdkValue) -> Outcome {
    let op = args
        .get_text("op")
        .ok_or_else(|| refused("InvalidInput", "store.cancel names its op"))?;
    let running = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
    let flag = running.get(op).ok_or_else(|| {
        refused(
            "NotFound",
            format!("no upgrade {op} is running on this machine"),
        )
    })?;
    flag.store(true, Ordering::SeqCst);
    Ok(SdkValue::Map(Vec::new()))
}

/// The worker's `store.format { store }`: the format section of the file
/// under the worker's `root` (`crate::admin::status::formats`), read from its header.
pub fn format_in_worker(root: &Path, args: &SdkValue) -> Outcome {
    let store = args
        .get_text("store")
        .ok_or_else(|| refused("InvalidInput", "store.format names its Store"))?;
    layerfs_home::names::StoreName::parse(store)?;
    Ok(crate::admin::status::formats::sqlite_file(
        &paths::store_file(root, store),
        store,
    ))
}
