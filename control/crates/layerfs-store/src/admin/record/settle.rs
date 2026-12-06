//! Unified settle and lazy leftover cleanup for Store operations (#225 §8 step 2):
//! a dead owner's operation is decided from truth without byte I/O ([`decide`])
//! and applied once under the Store lock ([`apply`]), recording any leftover
//! bytes in `leftovers` ([`Leftover`]) to be deleted lazily in maintenance calls
//! ([`clean`]).
use crate::admin::record::intent;
use crate::admin::record::store::{self, StoreRecord};
use crate::admin::route::executor::{self, Executor};
use crate::backend::sqlite::family::{begin, ended, step_on};
use crate::backend::sqlite::step_request::StoreStep;
use crate::Related;
use layerfs_home::disk::{now_ms, with_field};
use layerfs_home::record::intent::{self as op, Op, Standing};
use layerfs_home::reply::outcome::refused;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// The Store record field holding pending leftover byte residues (R5).
pub const LEFTOVERS: &str = "leftovers";

/// Which side of an operation's atomic commit point a stopped run landed on (R2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    /// Before the commit point: the old state is the truth.
    Before,
    /// After the commit point: the new state is the truth.
    After,
}

/// One kind of leftover byte residue recorded in `leftovers` (R5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A whole Store copy (or worker Store folder) the record does not name.
    StoreCopy,
    /// A partial transfer file (`store.sqlite.incoming` or its worker folder).
    Partial,
    /// A staged backup snapshot (`backup.staging` or `.backup`).
    BackupStaged,
    /// A restore download folder (`store/.restore-*`) or orphan hard link.
    RestoreStaging,
    /// A compaction artifact beside the Store file.
    Compaction,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Self::StoreCopy => "store_copy",
            Self::Partial => "partial",
            Self::BackupStaged => "backup_staged",
            Self::RestoreStaging => "restore_staging",
            Self::Compaction => "compaction",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "store_copy" => Some(Self::StoreCopy),
            "partial" => Some(Self::Partial),
            "backup_staged" => Some(Self::BackupStaged),
            "restore_staging" => Some(Self::RestoreStaging),
            "compaction" => Some(Self::Compaction),
            _ => None,
        }
    }
}

/// One leftover byte residue recorded in the Store's `leftovers` list (R5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Leftover {
    /// The kind of residue.
    pub kind: Kind,
    /// The machine holding the residue.
    pub on: String,
    /// The `op` id that left it.
    pub by: String,
    /// When it was recorded, in milliseconds since 1970.
    pub at: i64,
}

impl Leftover {
    fn to_record(&self) -> SdkValue {
        SdkValue::map([
            ("kind", SdkValue::text(self.kind.as_str())),
            ("on", SdkValue::text(&self.on)),
            ("by", SdkValue::text(&self.by)),
            ("at", SdkValue::Int(self.at)),
        ])
    }

    fn from_record(value: &SdkValue) -> Option<Self> {
        Some(Self {
            kind: Kind::parse(value.get_text("kind")?)?,
            on: value.get_text("on")?.to_owned(),
            by: value.get_text("by")?.to_owned(),
            at: value.get_int("at").unwrap_or(0),
        })
    }
}

/// The outcome of settling a dead owner's operation (R2): which side it stopped
/// on, the updated record with `op` removed, and any leftovers to clean lazily.
#[derive(Clone, Debug)]
pub struct Settled {
    /// Which side of the commit point the operation stopped on.
    pub side: Side,
    /// The record after removing `op` and updating truth-derived fields.
    pub record: StoreRecord,
    /// Byte residues left for lazy maintenance cleanup.
    pub left: Vec<Leftover>,
}

/// The caller asking to settle `op`; used in Step 2 to preserve existing
/// `Unresolved` clearing rules until Step 3 drops `Unresolved` blocking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Caller<'a> {
    /// `store.move` targeting machine `to`.
    Move {
        /// Target machine of the move.
        to: &'a str,
    },
    /// `store.remove`.
    Remove,
    /// `store.compact`.
    Compact,
    /// `store.upgrade`.
    Upgrade,
    /// `backup.create`.
    Backup,
    /// `backup.restore`.
    Restore,
    /// `store.get --with live`.
    LiveRead,
}

/// Decoded `leftovers` entries on `record`.
pub fn leftovers(record: &StoreRecord) -> Vec<Leftover> {
    match record.field(LEFTOVERS) {
        Some(SdkValue::List(items)) => items.iter().filter_map(Leftover::from_record).collect(),
        _ => Vec::new(),
    }
}

/// Returns `record` with `items` as its `leftovers` field (omitted when empty).
pub fn with_leftovers(record: StoreRecord, items: &[Leftover]) -> StoreRecord {
    if items.is_empty() {
        record.without(LEFTOVERS)
    } else {
        let list = items.iter().map(Leftover::to_record).collect();
        record.with(LEFTOVERS, SdkValue::List(list))
    }
}

/// Appends `item` to `record`'s `leftovers` unless an entry with the same
/// `(kind, on, by)` is already recorded.
pub fn add_leftover(record: StoreRecord, item: Leftover) -> StoreRecord {
    let mut items = leftovers(&record);
    if !items.iter().any(|existing| {
        existing.kind == item.kind && existing.on == item.on && existing.by == item.by
    }) {
        items.push(item);
    }
    with_leftovers(record, &items)
}

/// Removes every `leftovers` entry left by operation `by`.
pub fn remove_leftover(record: StoreRecord, by: &str) -> StoreRecord {
    let mut items = leftovers(&record);
    let before = items.len();
    items.retain(|item| item.by != by);
    if items.len() == before {
        record
    } else {
        with_leftovers(record, &items)
    }
}

/// Reads truth for a dead owner's `op` without byte I/O (R2). Returns `None`
/// when the owner is alive or the operation is handled elsewhere (`worker-close`,
/// `store.remove`, `store.create`, or operations not yet wired).
pub fn decide(_home: &Path, record: &StoreRecord, op: &Op) -> Result<Option<Settled>> {
    if op.owner_alive() || op.phase() == intent::WORKER_CLOSE {
        return Ok(None);
    }
    match op.name() {
        name if intent::is_move(name) => crate::backend::sqlite::move_leftover::settle(record, op),
        _ => Ok(None),
    }
}

/// Applies `settled` under the Store lock while the record's `op` is still `id`,
/// appending `settled.left` to `leftovers`; no-op if `op` already changed (R4).
pub fn apply(home: &Path, store: &str, id: &str, settled: Settled) -> Result<StoreRecord> {
    let _store = store::lock(home, store)?;
    let current = StoreRecord::of(home, store)?;
    if current.op().is_none_or(|held| held.id() != id) {
        return Ok(current);
    }
    apply_locked(home, settled)
}

fn apply_locked(home: &Path, settled: Settled) -> Result<StoreRecord> {
    let mut record = settled.record.without(op::FIELD);
    for item in settled.left {
        record = add_leftover(record, item);
    }
    record.write(home)?;
    Ok(record)
}

/// Step 2 predicate: reproduces today's clearing rules (`intent::clearing` /
/// `settled_by_read` for `Unresolved`, plus dead `Stale` move intents).
pub fn settles_now(op: &Op, caller: Caller<'_>) -> bool {
    if op.owner_alive() || op.phase() == intent::WORKER_CLOSE {
        return false;
    }
    if intent::is_move(op.name()) {
        return match (op.standing(), caller) {
            (Standing::Stale, Caller::Move { .. } | Caller::Remove) => true,
            (Standing::Unresolved, Caller::Move { to }) => op.args().get_text("to") == Some(to),
            _ => false,
        };
    }
    false
}

/// Settles any dead `op` that `caller` clears now: reads without lock first,
/// and takes the Store lock only to decide and apply.
pub fn touch(home: &Path, store: &str, caller: Caller<'_>) -> Result<StoreRecord> {
    let record = StoreRecord::of(home, store)?;
    let Some(op) = record.op() else {
        return Ok(record);
    };
    if !settles_now(&op, caller) {
        return Ok(record);
    }
    let _store = store::lock(home, store)?;
    let record = StoreRecord::of(home, store)?;
    let Some(op) = record.op().filter(|op| settles_now(op, caller)) else {
        return Ok(record);
    };
    let Some(settled) = decide(home, &record, &op)? else {
        return Ok(record);
    };
    apply_locked(home, settled)
}

#[derive(Clone, PartialEq, Eq)]
struct Pending {
    kind: Kind,
    on: String,
    by: Option<String>,
}

fn pending_cleanups(record: &StoreRecord) -> Vec<Pending> {
    let mut items = Vec::new();
    for item in leftovers(record) {
        if matches!(item.kind, Kind::StoreCopy | Kind::Partial) {
            items.push(Pending {
                kind: item.kind,
                on: item.on,
                by: Some(item.by),
            });
        }
    }
    if let Some(on) = record.text("incoming_on") {
        if !items.iter().any(|item| item.on == on) {
            items.push(Pending {
                kind: Kind::Partial,
                on: on.to_owned(),
                by: None,
            });
        }
    }
    if let Some(last) = record.field("last_transfer") {
        if last.get("retired") == Some(&SdkValue::Bool(false))
            && record.machine().ok().as_deref() == last.get_text("to")
        {
            if let Some(from) = last.get_text("from") {
                if !items.iter().any(|item| item.on == from) {
                    items.push(Pending {
                        kind: Kind::StoreCopy,
                        on: from.to_owned(),
                        by: None,
                    });
                }
            }
        }
    }
    items
}

fn is_unretired_source(record: &StoreRecord, on: &str) -> bool {
    record.field("last_transfer").is_some_and(|last| {
        last.get("retired") == Some(&SdkValue::Bool(false))
            && last.get_text("from") == Some(on)
            && record.machine().ok().as_deref() == last.get_text("to")
    })
}

fn remove_pending_entry(record: StoreRecord, item: &Pending) -> StoreRecord {
    let mut entries = leftovers(&record);
    let before = entries.len();
    if let Some(by) = &item.by {
        entries.retain(|e| !(e.by == *by && e.kind == item.kind && e.on == item.on));
    }
    if entries.len() != before {
        with_leftovers(record, &entries)
    } else {
        record
    }
}

/// Deletes recorded leftover bytes on Store `store` lazily at the start of a
/// maintenance call (R5). Each residue is removed via its existing step under
/// a short `retire` intent, then dropped from `leftovers` under the Store lock.
pub fn clean(home: &Path, store: &str, related: Related) -> Result<()> {
    let initial = StoreRecord::of(home, store)?;
    initial.unheld()?;
    let items = pending_cleanups(&initial);
    for item in items {
        let current = StoreRecord::of(home, store)?;
        current.unheld()?;
        let machine = current.machine()?;
        // Never delete the copy on the machine the Store record currently names.
        if machine == item.on {
            return Err(refused(
                "Conflict",
                format!(
                    "Store {store}'s record names leftover on its active machine {}; nothing was deleted",
                    item.on
                ),
            ));
        }
        let mut executor = executor::on_machine(home, &item.on)?;
        if let Executor::Worker(worker) = &mut executor {
            worker.ready()?;
        }
        let (from, to) = match item.kind {
            Kind::StoreCopy if is_unretired_source(&current, &item.on) => {
                (item.on.clone(), machine.clone())
            }
            _ => (machine, item.on.clone()),
        };
        let args = SdkValue::map([("from", SdkValue::text(&from)), ("to", SdkValue::text(&to))]);
        let op = Op::begin(intent::MOVE, "retire", args)?;
        begin(home, store, &op, related, |now| {
            now.unheld()?;
            if now.machine().ok().as_deref() == Some(item.on.as_str())
                || !pending_cleanups(now).contains(&item)
            {
                return Err(refused(
                    "Conflict",
                    format!("Store {store} changed meanwhile; nothing was deleted"),
                ));
            }
            Ok(())
        })?;
        let retire = match executor {
            Executor::Local => StoreStep::Retire,
            Executor::Worker(_) => StoreStep::Remove,
        };
        if let Err(refusal) = step_on(home, &mut executor, store, retire) {
            ended(home, store, &op, "retire", &refusal, false, None);
            return Err(refusal);
        }
        let _store = store::lock(home, store)?;
        let mut now = StoreRecord::of(home, store)?;
        if now.op().is_some_and(|held| held.id() == op.id()) {
            now = now.without(op::FIELD);
        }
        now = remove_pending_entry(now, &item);
        if now.text("incoming_on") == Some(item.on.as_str()) {
            now = now.without("incoming_on");
        }
        if is_unretired_source(&now, &item.on) {
            if let Some(last) = now.field("last_transfer").cloned() {
                let last = with_field(last, "retired", SdkValue::Bool(true));
                now = now.with("last_transfer", last);
            }
        }
        now.write(home)?;
    }
    Ok(())
}

/// Current time in milliseconds since 1970, for callers recording leftovers.
pub fn stamp() -> i64 {
    now_ms()
}
