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
use crate::admin::record::store::{self, StoreRecord};
use layerfs_home::disk::with_field;
use layerfs_home::record::intent::{self, Op, Standing};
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

/// Only a running operation blocks Store leases or Store calls; a dead
/// Store `op` settles to `last_op` on the next call taking the record.
pub fn blocks(op: &Op) -> bool {
    op.standing() == Standing::Running && (exclusive(op.name()) || op.phase() == WORKER_CLOSE)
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
/// the Store's lock. Refused `Busy` while a live process runs an operation
/// on the Store; any dead non-fence `op` that raced in is settled to
/// `last_op`. Answers the operation, for [`advance`], [`clear`] and
/// [`leave`].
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
    let mut record = StoreRecord::of(home, store)?;
    record.unheld()?;
    if let Some(held) = record.op() {
        if held.phase() == WORKER_CLOSE {
            return Err(layerfs_home::reply::outcome::refused(
                "InUse",
                format!("Store {store} has a pending host worker close fence"),
            ));
        }
        record = record.settle_op_as(&held, "stopped", layerfs_home::disk::now_ms());
    }
    record
        .with(intent::FIELD, op.to_record().clone())
        .write(home)?;
    Ok(op)
}

/// [`begin`] that never refuses: the operation is recorded unless a live
/// process's operation or `WORKER_CLOSE` fence is on the Store (none is
/// answered then). A dead operation a gone process left is recorded as
/// `last_op` and replaced.
pub fn mark(
    home: &Path,
    store: &str,
    name: &str,
    phase: &str,
    args: SdkValue,
) -> Result<Option<Op>> {
    let op = Op::begin(name, phase, args)?;
    let _store = store::lock(home, store)?;
    let mut record = StoreRecord::of(home, store)?;
    if record
        .op()
        .is_some_and(|held| held.standing() == Standing::Running || held.phase() == WORKER_CLOSE)
    {
        return Ok(None);
    }
    if let Some(held) = record.op() {
        record = record.settle_op_as(&held, "stopped", layerfs_home::disk::now_ms());
    }
    record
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
    let next = op.clone().at(phase);
    replace_stop(home, store, op.id(), Some(&next), stop)?;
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
/// while waiting on the Store's lock.
pub(crate) fn finish_with_stop(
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
    extra(record.finish_op(op.name())).write(home)?;
    Op::clear_ended_in_process(op.id());
    Ok(())
}

/// Ends active `op` on Store `store` after a refusal: `uncertain` leaves `op`
/// unowned and uncertain; `"Stopped"` settles `op` (at `refusal`'s phase when
/// present) into `last_op` (`"stopped"`); any other refusal drops `op` or
/// restores `previous`. Applies `extra` under the Store's lock on definite
/// outcomes while `op.id()` still holds the record.
pub(crate) fn end_refusal(
    home: &Path,
    store: &str,
    op: &Op,
    refusal: &SdkRefusal,
    uncertain: bool,
    previous: Option<&Op>,
    extra: impl FnOnce(StoreRecord, &Op) -> StoreRecord,
) -> Result<()> {
    if uncertain {
        leave(home, store, op, &refusal.message);
        return Ok(());
    }
    let stopped = (refusal.code == "Stopped").then(|| {
        let phase = refusal
            .detail
            .get_text("phase")
            .unwrap_or_else(|| op.phase());
        op.clone().at(phase)
    });
    let result = (|| {
        let _store = if stopped.is_some() {
            store::lock_brief(home, store)?
        } else {
            store::lock(home, store)?
        };
        let record = StoreRecord::of(home, store)?;
        if record.op().is_none_or(|held| held.id() != op.id()) {
            return Ok(());
        }
        let target = stopped.as_ref().unwrap_or(op);
        let next = match &stopped {
            Some(stopped) => record.settle_op_as(stopped, "stopped", layerfs_home::disk::now_ms()),
            None => match previous {
                Some(prev) => record.with(intent::FIELD, prev.to_record().clone()),
                None => record.without(intent::FIELD),
            },
        };
        extra(next, target).write(home)
    })();
    if stopped.is_some() {
        match &result {
            Ok(()) => Op::clear_ended_in_process(op.id()),
            Err(_) => op.end_in_process(),
        }
    }
    result
}

/// Settles stopped `op` on Store `store` into `last_op` (`"stopped"`) and
/// drops `op`, while the record still holds `op.id()`.
pub(crate) fn stop(home: &Path, store: &str, op: &Op) -> Result<()> {
    let _store = store::lock(home, store)?;

    let record = StoreRecord::of(home, store)?;
    if record.op().is_none_or(|held| held.id() != op.id()) {
        return Ok(());
    }
    record
        .settle_op_as(op, "stopped", layerfs_home::disk::now_ms())
        .write(home)
}

/// Clears `last_op` on Store `store` when it names `call` and no operation
/// holds the record.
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
    if record.op().is_some() {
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
/// sidecar) to the next call taking the record; read-only calls read
/// `ready` (nothing runs). A record that cannot be written changes no
/// outcome.
pub fn leave(home: &Path, store: &str, op: &Op, message: &str) {
    let left = unowned(op.clone().as_uncertain());
    let _ = replace(home, store, op.id(), Some(&left));
    left.log_uncertain(home, "store", store, message);
}

/// `op` with no owner: no process answers for it any more.
fn unowned(op: Op) -> Op {
    let fields = with_field(op.to_record().clone(), "owner", SdkValue::Null);
    Op::decode(&fields).unwrap_or(op)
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
    replace_locked(
        home,
        store,
        id,
        op,
        store::lock_stoppable(home, store, stop)?,
    )
}

/// [`replace`] using a brief lock wait for shutdown cleanup under lock
/// contention.
pub(crate) fn replace_brief(home: &Path, store: &str, id: &str, op: Option<&Op>) -> Result<()> {
    replace_locked(home, store, id, op, store::lock_brief(home, store)?)
}

fn replace_locked(
    home: &Path,
    store: &str,
    id: &str,
    op: Option<&Op>,
    _lock: impl Sized,
) -> Result<()> {
    let record = StoreRecord::of(home, store)?;
    if record.op().is_none_or(|held| held.id() != id) {
        return Ok(());
    }
    match op {
        Some(op) => record.with(intent::FIELD, op.to_record().clone()),
        None => record.without(intent::FIELD),
    }
    .write(home)
}
