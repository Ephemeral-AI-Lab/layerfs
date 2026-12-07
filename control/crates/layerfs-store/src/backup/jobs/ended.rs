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
use crate::admin::record::settle::{self, Settled};
use crate::admin::record::store::{self, StoreRecord};
use crate::backup::copy::link::StoreLink;
use layerfs_home::disk::{now_ms, with_field};
use layerfs_home::record::intent::{self as op, Op};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// Decides a dead owner's `backup.create` intent from record truth without
/// byte I/O, recording `attempt` and `BackupStaged` when past `check`.
pub(crate) fn settle(record: &StoreRecord, op: &Op) -> Result<Option<Settled>> {
    if op.owner_alive() || op.phase() == intent::WORKER_CLOSE || op.name() != intent::BACKUP {
        return Ok(None);
    }
    let mut settled = record.clone().without(op::FIELD);
    if op.phase() == "check" && !op.uncertain() {
        return Ok(Some(Settled {
            record: settled,
            left: Vec::new(),
            projects: None,
        }));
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
        if let Ok(machine) = record.machine() {
            left.push(settle::Leftover {
                kind: settle::Kind::BackupStaged,
                on: machine,
                by: op.id().to_owned(),
                at: now_ms(),
            });
        }
    }
    Ok(Some(Settled {
        record: settled,
        left,
        projects: None,
    }))
}

/// Under Store `store`'s lock, applies `change` with `op` dropped, while
/// the record still holds `op`.
fn without_op(
    home: &Path,
    store: &str,
    op: &Op,
    change: impl FnOnce(StoreRecord) -> StoreRecord,
) -> Result<()> {
    let _store = store::lock(home, store)?;
    let found = StoreRecord::of(home, store)?;
    if found.op().is_none_or(|held| held.id() != op.id()) {
        return Ok(());
    }
    change(found.without(op::FIELD)).write(home)
}

/// The create `op` is about to send the copy of `file` (`bytes`, `sha256`)
/// through `bucket`: the link names it as `sending`
/// ([`crate::backup::copy::link::SENDING`]) before the first upload request,
/// while the record still holds `op`.
pub fn sending(
    home: &Path,
    store: &str,
    op: &Op,
    (bucket, file): (&str, &str),
    bytes: u64,
    sha256: &[u8; 32],
) -> Result<()> {
    let _store = store::lock(home, store)?;
    let found = StoreRecord::of(home, store)?;
    if found.op().is_none_or(|held| held.id() != op.id()) {
        return Ok(());
    }
    let link = StoreLink::with_sending(found.link(bucket), file, bytes, sha256);
    found.with_link(bucket, &link).write(home)
}

/// The transfer `op` worked: `op` dropped, any prior `last_op` of the same
/// call cleared, and the link to `bucket` set to `link`, in one record write.
pub fn finished(home: &Path, store: &str, op: &Op, bucket: &str, link: &StoreLink) -> Result<()> {
    without_op(home, store, op, |found| {
        found.clear_last_op_for(op.name()).with_link(bucket, link)
    })
}

/// The transfer `op` (`call` of `file` through `bucket`) failed with
/// `refusal`. A record that cannot be written changes no outcome.
pub fn failed(
    home: &Path,
    store: &str,
    op: &Op,
    (bucket, file, call): (&str, &str, &str),
    refusal: &SdkRefusal,
) {
    if refusal.code == "Unknown" {
        intent::leave(home, store, op, &refusal.message);
        return;
    }
    let _ = without_op(home, store, op, |found| {
        let link = StoreLink::with_attempt(found.link(bucket), file, call, &refusal.message);
        found.with_link(bucket, &link)
    });
}

/// Like [`failed`] for `backup.create`, also recording `Kind::BackupStaged` in
/// `leftovers` when unstaging failed (or marking `unstaged: true` on an
/// `Unknown` `op` once staged snapshots are already gone).
pub(crate) fn create_failed(
    home: &Path,
    store: &str,
    op: &Op,
    (bucket, file): (&str, &str),
    machine: &str,
    staged_left: bool,
    refusal: &SdkRefusal,
) {
    if refusal.code == "Unknown" {
        let recorded = if staged_left || op.phase() == "check" {
            op.clone()
        } else {
            op.clone().with_args(with_field(
                op.args().clone(),
                "unstaged",
                SdkValue::Bool(true),
            ))
        };
        intent::leave(home, store, &recorded, &refusal.message);
        return;
    }
    let _ = without_op(home, store, op, |mut found| {
        let link = StoreLink::with_attempt(found.link(bucket), file, "create", &refusal.message);
        found = found.with_link(bucket, &link);
        if staged_left {
            found = settle::add_leftover(
                found,
                settle::Leftover {
                    kind: settle::Kind::BackupStaged,
                    on: machine.to_owned(),
                    by: op.id().to_owned(),
                    at: now_ms(),
                },
            );
        }
        found
    });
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
