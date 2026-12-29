//! How a backup or a restore recorded as its Store's `op` ends, through the
//! Store's one operation helper ([`crate::admin::record::intent`]): a transfer that worked
//! drops `op` and sets its link in one record write (a create first names
//! the copy it is about to send in the link); a certain failure
//! drops `op` and writes what was tried to the link's `attempt`
//! ([`crate::admin::status::get::ATTEMPT`]), which `store.get`'s `backups` section reads;
//! an `Unknown` one leaves `op` uncertain for `settle` to turn into `last_op`
//! (recording `attempt` and any `backup_staged` leftover) on the next call
//! that takes the Store's record for an operation, such as the next
//! `backup create`; a live read observes only (R4).
use crate::admin::record::intent;
use crate::admin::record::settle;
use crate::admin::record::store::{self, StoreRecord};
use crate::backup::copy::link::StoreLink;
use layerfs_home::disk::{now_ms, with_field};
use layerfs_home::record::intent::Op;
use layerfs_home::record::settle::Decision;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;
use std::sync::atomic::AtomicBool;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// Decides a dead owner's `backup.create` intent from record truth without
/// byte I/O, recording `attempt` and `BackupStaged` when past `check`.
pub(crate) fn settle(record: &StoreRecord, op: &Op) -> settle::Decided {
    let mut settled = record.clone().without(layerfs_home::record::intent::FIELD);
    if op.phase() == "check" && !op.uncertain() {
        return Ok(Decision::Before(settle::Settled::kept(&settled)));
    }
    let bucket = op.args().get_text("bucket").map(str::to_owned);
    if let Some((bucket, link)) = bucket.and_then(|b| settled.link(&b).map(|link| (b, link))) {
        let file = op.args().get_text("file").unwrap_or_else(|| record.name());
        let message = attempt_message(op);
        let link = StoreLink::with_attempt(Some(link), file, intent::word(op.name()), &message);
        settled = settled.with_link(&bucket, &link);
    }
    let mut left = Vec::new();
    if op.phase() != "check" && op.args().get("unstaged") != Some(&SdkValue::Bool(true)) {
        let machine = match op.args().get_text("staged_on") {
            Some(on) => on.to_owned(),
            None => record.machine()?,
        };
        left.push(settle::Leftover {
            kind: settle::Kind::BackupStaged,
            on: machine,
            by: op.id().to_owned(),
            at: now_ms(),
        });
    }
    Ok(Decision::Before(settle::Settled {
        record: settled,
        left,
        projects: None,
    }))
}

/// The create `op` is about to send the copy of `file` (`bytes`, `sha256`)
/// through `bucket`: the link names it as `sending`
/// ([`crate::backup::copy::link::SENDING`]) before the first upload request,
/// while the record still holds `op`, and the record's `op` becomes `op`
/// (at `upload`) in the same write.
pub fn sending(
    home: &Path,
    store: &str,
    op: &Op,
    (bucket, file): (&str, &str),
    bytes: u64,
    sha256: &[u8; 32],
) -> Result<()> {
    sending_stoppable(home, store, op, (bucket, file), bytes, sha256, None)
}

/// [`sending`], waking and returning `Stopped` when `stop` is raised while
/// waiting on the Store's lock.
pub(crate) fn sending_stoppable(
    home: &Path,
    store: &str,
    op: &Op,
    (bucket, file): (&str, &str),
    bytes: u64,
    sha256: &[u8; 32],
    stop: Option<&AtomicBool>,
) -> Result<()> {
    let _store = store::lock_stoppable(home, store, stop)?;
    let found = StoreRecord::of(home, store)?;
    if !found
        .op()
        .is_some_and(|held| held.id() == op.id() && held.mine())
    {
        return Err(layerfs_home::reply::outcome::refused(
            "Conflict",
            format!("Store {store} no longer holds this backup"),
        ));
    }
    let link = StoreLink::with_sending(found.link(bucket), file, bytes, sha256);
    found
        .with_link(bucket, &link)
        .with(layerfs_home::record::intent::FIELD, op.to_record().clone())
        .write(home)
}

/// The transfer `op` worked: `op` dropped, any prior `last_op` of the same
/// call cleared, and the link to `bucket` set to `link`, in one record write.
pub fn finished(home: &Path, store: &str, op: &Op, bucket: &str, link: &StoreLink) -> Result<()> {
    finished_stoppable(home, store, op, bucket, link, None)
}

/// [`finished`], waking and returning `Stopped` when `stop` is raised while
/// waiting on the Store's lock.
pub(crate) fn finished_stoppable(
    home: &Path,
    store: &str,
    op: &Op,
    bucket: &str,
    link: &StoreLink,
    stop: Option<&AtomicBool>,
) -> Result<()> {
    intent::finish_with_stop(home, store, op, stop, |found| found.with_link(bucket, link))
}

/// [`finished_stoppable`]'s write, its failure as it came
/// ([`intent::finish_as_it_came`]), for a restore that answers it itself.
pub(crate) fn finished_as_it_came(
    home: &Path,
    store: &str,
    op: &Op,
    bucket: &str,
    link: &StoreLink,
    stop: Option<&AtomicBool>,
) -> Result<()> {
    intent::finish_as_it_came(home, store, op, stop, |found| found.with_link(bucket, link))
}

/// A restore's answer to a failure (`cause`) of a record write after it
/// installed the Store's files: it says the Store was replaced (`over`) or
/// created (`detail.committed`, S2). With `op`, the restore is left
/// uncertain for the next call to settle ([`intent::leave`]) and the
/// answer says so; only when that write fails too does it say the record
/// still names the restore running, beside it (S4, #373 review 3).
pub fn replaced(
    home: &Path,
    store: &str,
    over: bool,
    op: Option<Op>,
    cause: SdkRefusal,
) -> SdkRefusal {
    let left = op.map(|op| intent::leave(home, store, &op, &cause.message));
    let why = intent::cause_words(&cause.message).to_owned();
    let then = match &left {
        Some(Ok(())) => {
            "; the record keeps the restore as uncertain, and the next call that takes it settles it"
        }
        _ => "",
    };
    let made = if over { "replaced" } else { "created" };
    let mut refusal = cause;
    refusal.message = format!(
        "Store {store} was {made} by the restore, but its records were not all written: \
         {why}{then}"
    );
    refusal.detail = with_field(refusal.detail, "committed", SdkValue::Bool(true));
    intent::with_settle(refusal, left.unwrap_or(Ok(())))
}

/// A backup's answer to a failure (`refusal`) of its end after its upload
/// committed: it says the backup is in the bucket (`detail.committed`,
/// `detail.file`, `detail.object`; S2, #373 review 4).
pub fn uploaded(refusal: SdkRefusal, bucket: &str, file: &str, object: &str) -> SdkRefusal {
    let mut refusal = refusal;
    refusal.message = format!(
        "backup {file} is in bucket {bucket} as {object}, but its end was not written: {}",
        refusal.message
    );
    let detail = with_field(refusal.detail, "committed", SdkValue::Bool(true));
    let detail = with_field(detail, "file", SdkValue::text(file));
    refusal.detail = with_field(detail, "object", SdkValue::text(object));
    refusal
}

/// Settles a `backup.restore` `op` interrupted while acquiring the Store lock
/// after `install` and project records already committed: writes
/// `last_op { outcome: "stopped" }` and the restored `link`, or retires `op`
/// in-process if the Store lock stays held, answering that failure
/// ([`intent::unended`]) for the caller to carry beside its refusal (S4).
pub(crate) fn restore_committed_stopped(
    home: &Path,
    store: &str,
    op: &Op,
    bucket: &str,
    link: &StoreLink,
    refusal: &SdkRefusal,
) -> Result<()> {
    intent::end_refusal(home, store, op, refusal, false, None, |found, _| {
        found.with_link(bucket, link)
    })
}

fn attempt_for(settled: &Op, refusal: &SdkRefusal) -> String {
    if refusal.code == "Stopped" {
        attempt_message_known(settled, true)
    } else {
        refusal.message.clone()
    }
}

/// The transfer `op` (`call` of `file` through `bucket`) failed or stopped with
/// `refusal`. A record that cannot be written changes no outcome: the
/// failure is answered for the caller to carry beside `refusal`
/// ([`intent::with_settle`], S4, B6).
pub fn failed(
    home: &Path,
    store: &str,
    op: &Op,
    (bucket, file, call): (&str, &str, &str),
    refusal: &SdkRefusal,
) -> Result<()> {
    let uncertain = refusal.code == "Unknown";
    intent::end_refusal(
        home,
        store,
        op,
        refusal,
        uncertain,
        None,
        |found, settled| {
            let message = attempt_for(settled, refusal);
            let link = StoreLink::with_attempt(found.link(bucket), file, call, &message);
            found.with_link(bucket, &link)
        },
    )
}

/// Like [`failed`] for `backup.create`, also recording `Kind::BackupStaged` in
/// `leftovers` when unstaging failed (or marking `unstaged: true` on an
/// `Unknown` `op` once staged snapshots are already gone). Answers as
/// [`failed`] does.
pub(crate) fn create_failed(
    home: &Path,
    store: &str,
    op: &Op,
    (bucket, file): (&str, &str),
    machine: &str,
    staged_left: bool,
    refusal: &SdkRefusal,
) -> Result<()> {
    let uncertain = refusal.code == "Unknown";
    let recorded = if uncertain && !staged_left && op.phase() != "check" {
        Some(op.clone().with_args(with_field(
            op.args().clone(),
            "unstaged",
            SdkValue::Bool(true),
        )))
    } else {
        None
    };
    let op = recorded.as_ref().unwrap_or(op);
    intent::end_refusal(
        home,
        store,
        op,
        refusal,
        uncertain,
        None,
        |mut found, settled| {
            let message = attempt_for(settled, refusal);
            let link = StoreLink::with_attempt(found.link(bucket), file, "create", &message);
            found = found.with_link(bucket, &link);
            if staged_left {
                found = settle::add_leftover(
                    found,
                    settle::Leftover {
                        kind: settle::Kind::BackupStaged,
                        on: machine.to_owned(),
                        by: settled.id().to_owned(),
                        at: now_ms(),
                    },
                );
            }
            found
        },
    )
}

/// The attempt error recorded when a gone owner left `op` unsettled.
pub(crate) fn attempt_message(op: &Op) -> String {
    attempt_message_known(op, !op.uncertain())
}

pub(crate) fn attempt_message_known(op: &Op, stopped: bool) -> String {
    if stopped {
        format!("stopped in phase {}", op.phase())
    } else {
        format!(
            "its outcome is not known: its process ended in phase {}",
            op.phase()
        )
    }
}
