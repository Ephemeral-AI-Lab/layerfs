//! `store.leftovers` (stopfix J3; owner decision I1, 2026-12-07: doctors
//! are read-only): what an ended operation left, from the Store's record
//! and cheap reads of this computer's files, with no lock, worker or
//! write. A dead owner's `op` waits for the call that settles it, and each
//! `leftovers` entry, as `store get` shows it (`leftovers`,
//! `leftover_bytes`), for the call that deletes it: the Store's next
//! maintenance call, and `store compact` takes every kind. The doctor
//! settles and deletes nothing; no remedy is proven (D6), so its reason
//! names the call.
use super::LEFTOVERS;
use crate::doctor::verdict::{Status, Verdict};
use layerfs_home::record::intent::Standing;
use layerfs_home::reply::outcome::shell_word;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::admin::record::store::StoreRecord;
use layerfs_store::admin::status::get::leftovers_shown;
use std::path::Path;

/// The maintenance call that settles a dead `op` and deletes every kind
/// of leftover.
pub const CALL: &str = "store.compact";

/// `store.leftovers` of Store `record`: `ok` when its record holds neither
/// a dead owner's `op` nor a leftover, else a warning that names both, with
/// the call that settles and deletes them.
pub fn check(home: &Path, record: &StoreRecord) -> Verdict {
    let dead = record.op().filter(|op| !op.owner_alive());
    let (rows, bytes) = leftovers_shown(home, record);
    let count = match &rows {
        SdkValue::List(items) => items.len(),
        _ => 0,
    };
    if dead.is_none() && count == 0 {
        return Verdict::ok();
    }
    let line = format!("layerfs store compact {}", shell_word(record.name()));
    let ended = dead.as_ref().map(|op| {
        format!(
            "its {} ended with its process in phase {}",
            op.name(),
            op.phase()
        )
    });
    let left = (count > 0).then(|| {
        let size = match bytes {
            SdkValue::Int(bytes) => format!(" ({bytes} bytes)"),
            _ => String::new(),
        };
        let plural = if count == 1 { "" } else { "s" };
        format!("{count} leftover{plural} of an ended operation{size} wait")
    });
    let message = match (ended, left) {
        (Some(ended), None) => format!("{ended}; `{line}` settles it"),
        (None, Some(left)) => format!("{left}; `{line}` deletes them"),
        (Some(ended), Some(left)) => {
            format!("{ended}, and {left}; `{line}` settles and deletes them")
        }
        (None, None) => unreachable!("checked above"),
    };
    let call = |yes: bool| match yes {
        true => SdkValue::text(CALL),
        false => SdkValue::Null,
    };
    let op = dead.as_ref().map_or(SdkValue::Null, |op| {
        let standing = match op.standing() {
            Standing::Unresolved => "unresolved",
            _ => "stale",
        };
        SdkValue::map([
            ("name", SdkValue::text(op.name())),
            ("phase", SdkValue::text(op.phase())),
            ("id", SdkValue::text(op.id())),
            ("standing", SdkValue::text(standing)),
        ])
    });
    let evidence = SdkValue::map([
        ("op", op),
        ("settled_by", call(dead.is_some())),
        ("leftovers", rows),
        ("leftover_bytes", bytes),
        ("cleaned_by", call(count > 0)),
    ]);
    Verdict::found(Status::Warning, LEFTOVERS, message)
        .evidence(evidence)
        .no_fix(format!(
            "no proven remedy (D6), and a doctor settles and deletes nothing: `{line}` settles the operation and deletes every leftover; the Store's other maintenance calls (`store move`, `store upgrade`, `backup create`, `backup restore`) do too, a compaction's leftover aside"
        ))
}
