//! The one operation a Store's record holds (`op`, #536 §7.1; call surface
//! 2.0): a move, a remove, a compaction, an upgrade, a backup or a restore,
//! recorded so every client reads the Store as `busy` while it runs; once
//! its owner is gone, read-only calls read the Store as `ready` and the next
//! call taking the record settles it into `last_op`.
//!
//! A move, a remove and an upgrade hold the Store to themselves and are
//! written by their own calls (`sqlite::family::begin`, and
//! `postgresql::family::begin` for an upgrade of a PostgreSQL Store). The others record a marker
//! with the functions here: [`begin`] (refused while another operation
//! holds the Store) or [`mark`] (never refused: the Store's own admission
//! decides), then [`advance`] as the phases go, and [`clear`] when the
//! outcome is known or [`leave`] when it is not. A marker refuses no lease
//! and no Store call (`StoreRecord::unblocked`).
//!
//! No failure to end an `op` is dropped (S4, B6): a call keeps its own
//! answer and carries the failure beside it ([`beside`]), and an `op` whose
//! end could not be written reads ended in this process
//! ([`Op::end_in_process`]) while the failure says the record still names
//! it ([`unended`]).
use crate::admin::record::store::{self, StoreRecord};
use layerfs_home::record::intent::{self, Op};
use layerfs_home::reply::outcome::refused;
use layerfs_home::reply::time;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;
use std::sync::atomic::AtomicBool;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// A sqlite Store's move between this computer and a machine.
pub const MOVE: &str = "store.move";
/// A sqlite Store's removal.
pub const REMOVE: &str = "store.remove";
/// A sqlite Store made on a machine.
pub const CREATE: &str = "store.create";
/// A compaction.
pub const COMPACT: &str = "store.compact";
/// An in-place format upgrade (#804).
pub const UPGRADE: &str = "store.upgrade";
/// A backup to a bucket.
pub const BACKUP: &str = "backup.create";
/// A restore from a bucket over the Store.
pub const RESTORE: &str = "backup.restore";
/// Exclusive admission fence while a native worker releases its lease.
pub const WORKER_CLOSE: &str = "worker-close";

/// What failed beside a call's own outcome (S4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Beside {
    /// Ending or settling the call's own entry in a record (`detail.settle`).
    Settle,
    /// Removing what the call made (`detail.cleanup`).
    Cleanup,
    /// Marking an entry its call left uncertain, after settling it failed
    /// (`detail.settle`, which keeps that first failure).
    Mark,
}

impl Beside {
    fn key(self) -> &'static str {
        match self {
            Beside::Settle | Beside::Mark => "settle",
            Beside::Cleanup => "cleanup",
        }
    }

    fn words(self) -> &'static str {
        match self {
            Beside::Settle => "settling its entry failed too",
            Beside::Cleanup => "cleaning up failed too",
            Beside::Mark => "marking it uncertain failed too",
        }
    }
}

/// What a lock's expiry (and a few other refusals) adds about its own
/// wait or step: true of that alone (S2).
const OWN_WAIT: &str = "; nothing was changed";

/// `message`, a failure's words, without its `; nothing was changed`:
/// what the failure says once it goes beside another answer or into one,
/// which may follow an effect that already happened (S2, #373 review F1).
/// The one place that strips it: [`beside`], [`unended`] and a remove that
/// did not finish use it.
pub fn cause_words(message: &str) -> &str {
    message.strip_suffix(OWN_WAIT).unwrap_or(message)
}

/// `refusal`, the call's own answer, with `failure` beside it (S4): the
/// message gains `; settling its entry failed too: <failure>` (or
/// `; cleaning up failed too: <failure>`) and the detail `settle` (or
/// `cleanup`) `{ code, message }`, the failure's words without its
/// `; nothing was changed` ([`cause_words`]). The code stays the call's. A
/// detail that already has the key keeps the first failure there; the
/// message still names the later one. The one place that builds
/// `detail.settle`.
pub fn beside(mut refusal: SdkRefusal, what: Beside, failure: &SdkRefusal) -> SdkRefusal {
    let words = cause_words(&failure.message);
    refusal.message = format!("{}; {}: {words}", refusal.message, what.words());
    if refusal.detail.get(what.key()).is_none() {
        let field = SdkValue::map([
            ("code", SdkValue::text(&failure.code)),
            ("message", SdkValue::text(words)),
        ]);
        refusal.detail = layerfs_home::disk::with_field(refusal.detail, what.key(), field);
    }
    refusal
}

/// `stop`, a call's own `Stopped` (its phase and machine), answered in
/// place of a step's `Stopped` (`from`), with the failures `from` carried
/// beside it (`detail.settle`, `detail.cleanup`): a call naming its own
/// phase keeps what the step could not end or remove (S4, #373 review 2).
pub fn restopped(mut stop: SdkRefusal, from: &SdkRefusal) -> SdkRefusal {
    for what in [Beside::Settle, Beside::Cleanup] {
        let Some(field) = from.detail.get(what.key()) else {
            continue;
        };
        let code = field.get_text("code").unwrap_or("Failed");
        let message = field.get_text("message").unwrap_or_default();
        let failure = layerfs_home::reply::outcome::refused(code, message);
        stop = beside(stop, what, &failure);
    }
    stop
}

/// `refusal` with the end of its `op` beside it when that failed
/// ([`beside`] with [`Beside::Settle`]).
pub fn with_settle(refusal: SdkRefusal, settled: Result<()>) -> SdkRefusal {
    match settled {
        Ok(()) => refusal,
        Err(failure) => beside(refusal, Beside::Settle, &failure),
    }
}

/// The failure of an end of `op` on Store `store` that could not be
/// written (`cause`, whose code it keeps, in its [`cause_words`]): the
/// record still names `op`, so other processes read it running until this
/// process ends; this process reads it ended ([`Op::end_in_process`],
/// which the caller marks), and the next call that takes the record once
/// its owner is gone settles it. A record that is gone (`NotFound`: the
/// record, or the Store's whole folder) names nothing, and the failure
/// says so instead (#373 review F2).
pub fn unended(store: &str, op: &Op, cause: &SdkRefusal) -> SdkRefusal {
    let mut refusal = cause.clone();
    let (name, id, phase) = (op.name(), op.id(), op.phase());
    let why = cause_words(&cause.message);
    refusal.message = match cause.code.as_str() {
        "NotFound" => format!(
            "Store {store}'s record is gone, so nothing names {name} ({id}, phase {phase}) any \
             more: {why}"
        ),
        _ => format!(
            "Store {store}'s record still names {name} ({id}, phase {phase}) as running in \
             process {}: {why}; other processes read it running until that process ends, and \
             the next call that takes the record then settles it",
            op.pid()
        ),
    };
    refusal
}

/// Whether `name` is a move, `store.move`.
pub fn is_move(name: &str) -> bool {
    name == MOVE
}

/// Whether operation `name` holds the Store to itself, so no lease is
/// granted and no Store call runs beside it: every operation but a
/// compaction and a backup, which run beside the Store's readers under the
/// Store's own admission.
pub fn exclusive(name: &str) -> bool {
    !matches!(name, COMPACT | BACKUP)
}

/// The word a state's `op.name` shows for operation `name`: `move`,
/// `remove`, `compact`, `upgrade`, `backup` or `restore` (`create` while a
/// Store is made on a machine); any other name by its last word.
pub fn word(name: &str) -> &str {
    match name {
        _ if is_move(name) => "move",
        UPGRADE => "upgrade",
        BACKUP => "backup",
        RESTORE => "restore",
        other => other.rsplit('.').next().unwrap_or(other),
    }
}

/// `op` as a refusal's next step and a state's companion show it:
/// `{ name, phase, started_at }`.
pub fn shown(op: &Op) -> SdkValue {
    let started = op.to_record().get_int("started");
    shown_as(word(op.name()), op.phase(), started)
}

/// An operation `name` in `phase`, started at `started` (ms since 1970),
/// as [`shown`] shows one: `{ name, phase, started_at }`.
pub fn shown_as(name: &str, phase: &str, started: Option<i64>) -> SdkValue {
    SdkValue::map([
        ("name", SdkValue::text(name)),
        ("phase", SdkValue::text(phase)),
        (
            "started_at",
            started.map_or(SdkValue::Null, |ms| SdkValue::Text(time::iso(ms))),
        ),
    ])
}

/// Records operation `name` of this process on Store `store`, at `phase`,
/// with `args` (what a state and the doctor need; `Null` for none), under
/// the Store's lock. The caller settles first (`settle::touch`); any `op`
/// still on the record refuses: `Busy` while its owner lives or the settle
/// core could not prove it ended (S3, B3), `InUse` for a host worker's close
/// fence. Answers the operation, for [`advance`], [`clear`] and [`leave`].
pub fn begin(home: &Path, store: &str, name: &str, phase: &str, args: SdkValue) -> Result<Op> {
    begin_stop(home, store, name, phase, args, None)
}

/// [`begin`], waking and returning `Stopped` when `stop` is raised while
/// waiting on the Store's lock.
pub fn begin_stop(
    home: &Path,
    store: &str,
    name: &str,
    phase: &str,
    args: SdkValue,
    stop: Option<&AtomicBool>,
) -> Result<Op> {
    let op = Op::begin(name, phase, args)?;
    let _store = store::lock_stoppable(home, store, stop)?;
    let record = StoreRecord::of(home, store)?;
    record.require_settled()?;
    record
        .with(intent::FIELD, op.to_record().clone())
        .write(home)?;
    Ok(op)
}

/// [`begin`] that never refuses: the operation is recorded unless the Store
/// holds an `op` (a live process's, a `WORKER_CLOSE` fence, or a dead one
/// the settle core kept: none is answered then). It never settles an `op`
/// itself (B3).
pub fn mark(
    home: &Path,
    store: &str,
    name: &str,
    phase: &str,
    args: SdkValue,
) -> Result<Option<Op>> {
    let _store = store::lock(home, store)?;
    let record = StoreRecord::of(home, store)?;
    mark_locked(home, &record, name, phase, args)
}

/// The caller has already read the record under the Store lock.
pub(crate) fn mark_locked(
    home: &Path,
    record: &StoreRecord,
    name: &str,
    phase: &str,
    args: SdkValue,
) -> Result<Option<Op>> {
    let op = Op::begin(name, phase, args)?;
    let op = if name == COMPACT {
        op.as_uncertain()
    } else {
        op
    };
    if record.has_intent() {
        return Ok(None);
    }
    record
        .clone()
        .with(intent::FIELD, op.to_record().clone())
        .write(home)?;
    Ok(Some(op))
}

/// `op` moved to `phase`, in Store `store`'s record too while the record
/// still holds it.
pub fn advance(home: &Path, store: &str, op: &mut Op, phase: &str) -> Result<()> {
    advance_stop(home, store, op, phase, None)
}

/// [`advance`], waking and returning `Stopped` when `stop` is raised while
/// waiting on the Store's lock without mutating `op`.
pub fn advance_stop(
    home: &Path,
    store: &str,
    op: &mut Op,
    phase: &str,
    stop: Option<&AtomicBool>,
) -> Result<()> {
    // a phase already recorded is not written again, however many progress
    // events report it (D3)
    if op.phase() == phase {
        return Ok(());
    }
    let mut next = op.clone().at(phase);
    let moving = op.name() == MOVE;
    if moving && phase == "install" {
        next = next.as_uncertain();
    }
    replace_if(
        home,
        store,
        op.id(),
        Some(&next),
        stop,
        (moving || op.name() == RESTORE).then_some(op),
    )?;
    *op = next;
    Ok(())
}

/// Drops `op` from Store `store`'s record: its outcome is known. Nothing
/// is written when the record holds another operation or none.
pub fn clear(home: &Path, store: &str, op: &Op) -> Result<()> {
    replace(home, store, op.id(), None)
}

/// Completes `op` on Store `store`: drops `op` while its id still matches
/// and clears any prior `last_op` for the same operation name.
pub fn finish(home: &Path, store: &str, op: &Op) -> Result<()> {
    finish_with(home, store, op, |record| record)
}

/// [`finish`], applying `extra` under the Store's lock before writing.
pub(crate) fn finish_with(
    home: &Path,
    store: &str,
    op: &Op,
    extra: impl FnOnce(StoreRecord) -> StoreRecord,
) -> Result<()> {
    finish_with_stop(home, store, op, None, extra)
}

/// [`finish_with`], waking and returning `Stopped` when `stop` is raised
/// while waiting on the Store's lock. A finish that could not be written
/// leaves `op` ended in this process and answers [`unended`] (B6).
pub(crate) fn finish_with_stop(
    home: &Path,
    store: &str,
    op: &Op,
    stop: Option<&AtomicBool>,
    extra: impl FnOnce(StoreRecord) -> StoreRecord,
) -> Result<()> {
    ended_here(store, op, finish_as_it_came(home, store, op, stop, extra))
}

/// The write [`finish_with_stop`] makes, its failure as it came: for a
/// caller that answers it itself, then marks the end ([`ended_here`]).
pub(crate) fn finish_as_it_came(
    home: &Path,
    store: &str,
    op: &Op,
    stop: Option<&AtomicBool>,
    extra: impl FnOnce(StoreRecord) -> StoreRecord,
) -> Result<()> {
    let _store = store::lock_stoppable(home, store, stop)?;
    let record = StoreRecord::of(home, store)?;
    if record.op().is_none_or(|held| held.id() != op.id()) {
        return Ok(());
    }
    if op.name() == RESTORE && record.field(intent::FIELD) != Some(op.to_record()) {
        return Err(refused("Conflict", "restore ownership changed"));
    }
    extra(record.finish_op(op.name())).write(home)
}

/// The end of `op` as written (`result`): cleared from this process's
/// ended set once written, marked in it when not, and the failure answered
/// as [`unended`].
pub(crate) fn ended_here(store: &str, op: &Op, result: Result<()>) -> Result<()> {
    match result {
        Ok(()) => {
            Op::clear_ended_in_process(op.id());
            Ok(())
        }
        Err(cause) => {
            op.end_in_process();
            Err(unended(store, op, &cause))
        }
    }
}

/// Ends active `op` on Store `store` after a refusal: `uncertain` leaves `op`
/// unowned and uncertain; `"Stopped"` settles `op` (at `refusal`'s phase when
/// present) into `last_op` (`"stopped"`); any other refusal drops `op`.
/// Applies `extra` under the Store's lock on definite
/// outcomes while `op.id()` still holds the record. Every end waits for the
/// Store's lock as any record write does, bounded and never stopped (B6): a
/// holder that keeps it for a moment no longer leaves the `op` owned by this
/// live process, which every other process would read `Running`. An end
/// that still could not be written (a lock held past the bound, a record
/// that could not be read or written) leaves the `op` on the record, ended
/// for this process's own reads ([`Op::end_in_process`]), and answers
/// [`unended`]: the caller carries it beside its own answer ([`with_settle`]).
#[cfg(unix)]
pub(crate) fn end_refusal(
    home: &Path,
    store: &str,
    op: &Op,
    refusal: &SdkRefusal,
    uncertain: bool,
    extra: impl FnOnce(StoreRecord, &Op) -> StoreRecord,
) -> Result<()> {
    end_refusal_at(home, store, op, None, refusal, uncertain, extra)
}

/// A move or remove can fail between recorded phases. Compare the actual
/// marker under lock before recording the phase the caller reached.
#[cfg(unix)]
pub(crate) fn end_refusal_at(
    home: &Path,
    store: &str,
    written: &Op,
    phase: Option<&str>,
    refusal: &SdkRefusal,
    uncertain: bool,
    extra: impl FnOnce(StoreRecord, &Op) -> StoreRecord,
) -> Result<()> {
    let expected = (phase.is_some() || written.name() == RESTORE).then_some(written);
    let reached = phase.map(|p| written.clone().at(p));
    let op = reached.as_ref().unwrap_or(written);
    if uncertain {
        return leave_if(home, store, op, &refusal.message, expected);
    }
    let stopped = (refusal.code == "Stopped").then(|| {
        let phase = refusal
            .detail
            .get_text("phase")
            .unwrap_or_else(|| op.phase());
        op.clone().at(phase)
    });
    let result = (|| {
        let _store = store::lock(home, store)?;
        let record = StoreRecord::of(home, store)?;
        if record.op().is_none_or(|held| held.id() != op.id()) {
            return Ok(());
        }
        if expected.is_some_and(|held| record.field(intent::FIELD) != Some(held.to_record())) {
            return Ok(());
        }
        let target = stopped.as_ref().unwrap_or(op);
        let next = match &stopped {
            Some(stopped) => record.settle_op_as(stopped, "stopped", layerfs_home::disk::now_ms()),
            None => record.without(intent::FIELD),
        };
        extra(next, target).write(home)
    })();
    ended_here(store, op, result)
}

/// Clears `last_op` on Store `store` when it names `call` and no operation
/// holds the record.
#[cfg(unix)]
pub(crate) fn clear_last_op(home: &Path, store: &str, call: &str) -> Result<()> {
    let initial = StoreRecord::of(home, store)?;
    if initial
        .field(store::LAST_OP)
        .and_then(|v| v.get_text("name"))
        != Some(call)
    {
        return Ok(());
    }
    let _store = store::lock(home, store)?;
    let record = StoreRecord::of(home, store)?;
    if record.has_intent() {
        return Ok(());
    }
    let cleared = record.clone().clear_last_op_for(call);
    if cleared.to_record() != record.to_record() {
        cleared.write(home)?;
    }
    Ok(())
}

/// Keeps `op` in Store `store`'s record with its outcome unknown and no
/// owner (`uncertain: true`), logs it to `log/uncertain.jsonl` with
/// `message`, and leaves settlement into `last_op` (and any leftover
/// sidecar) to the next call that takes the record for an operation;
/// read-only calls read
/// `ready` (nothing runs). A record that cannot be written changes no
/// outcome: `op` reads ended in this process, the log line says the record
/// was not written, and the failure is answered as [`unended`] for the
/// caller to carry beside its own answer (B6).
pub fn leave(home: &Path, store: &str, op: &Op, message: &str) -> Result<()> {
    leave_if(
        home,
        store,
        op,
        message,
        (op.name() == RESTORE).then_some(op),
    )
}

fn leave_if(home: &Path, store: &str, op: &Op, message: &str, expected: Option<&Op>) -> Result<()> {
    let left = op.clone().as_uncertain().unowned();
    let written = replace_if(home, store, op.id(), Some(&left), None, expected);
    match &written {
        Ok(()) => left.log_uncertain(home, "store", store, message),
        Err(cause) => left.log_uncertain(
            home,
            "store",
            store,
            &format!(
                "{message}; the record could not be written: {}",
                cause.message
            ),
        ),
    }
    written.map_err(|cause| {
        op.end_in_process();
        unended(store, op, &cause)
    })
}

/// Under the Store's lock, replaces the record's `op` with `op` (`None`
/// drops it) while it is still the operation `id`: an operation never
/// overwrites another's.
pub fn replace(home: &Path, store: &str, id: &str, op: Option<&Op>) -> Result<()> {
    replace_stop(home, store, id, op, None)
}

/// [`replace`], waking and returning `Stopped` when `stop` is raised while
/// waiting on the Store's lock.
pub fn replace_stop(
    home: &Path,
    store: &str,
    id: &str,
    op: Option<&Op>,
    stop: Option<&AtomicBool>,
) -> Result<()> {
    replace_if(home, store, id, op, stop, None)
}

#[cfg(unix)]
pub(crate) fn replace_held(
    home: &Path,
    store: &str,
    written: &Op,
    next: &Op,
    stop: Option<&AtomicBool>,
) -> Result<()> {
    replace_if(home, store, written.id(), Some(next), stop, Some(written))
}

fn replace_if(
    home: &Path,
    store: &str,
    id: &str,
    op: Option<&Op>,
    stop: Option<&AtomicBool>,
    expected: Option<&Op>,
) -> Result<()> {
    let _lock = store::lock_stoppable(home, store, stop)?;
    let record = StoreRecord::of(home, store)?;
    if record.op().is_none_or(|held| held.id() != id)
        || expected.is_some_and(|held| record.field(intent::FIELD) != Some(held.to_record()))
    {
        // A late clear or handoff rollback must leave the new owner alone.
        // A forward step needs proof that its recovery marker was written.
        if op.is_some_and(|next| next.id() == id) {
            return Err(refused("Conflict", format!("Store {store} changed owner")));
        }
        return Ok(());
    }
    match op {
        Some(op) => record.with(intent::FIELD, op.to_record().clone()),
        None => record.without(intent::FIELD),
    }
    .write(home)
}
