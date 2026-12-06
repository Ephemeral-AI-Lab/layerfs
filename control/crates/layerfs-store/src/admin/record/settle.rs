//! Settle and lazy leftover cleanup for `store.move` (#225 step 2):
//! a dead owner's move intent is decided from record truth without byte I/O,
//! recording leftovers in `leftovers` to be deleted lazily in maintenance calls.
use crate::admin::record::intent;
use crate::admin::record::store::{self, StoreRecord};
use crate::admin::route::executor::{self, Executor};
use crate::backend::sqlite::family::{begin, ended, step_on};
use crate::backend::sqlite::step_request::StoreStep;
use crate::Related;
use layerfs_home::disk::{paths, with_field};
use layerfs_home::record::intent::{self as op, Op, Standing};
use layerfs_home::reply::outcome::{failed, refused};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;

type Result<T> = std::result::Result<T, SdkRefusal>;

const LEFTOVERS: &str = "leftovers";

/// Kind of leftover byte residue recorded in `leftovers`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Whole Store copy (or worker folder) not named by the record.
    StoreCopy,
    /// Partial transfer file (`store.sqlite.incoming` or worker folder).
    Partial,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Self::StoreCopy => "store_copy",
            Self::Partial => "partial",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "store_copy" => Some(Self::StoreCopy),
            "partial" => Some(Self::Partial),
            _ => None,
        }
    }
}

/// One leftover byte residue entry recorded in `leftovers`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Leftover {
    /// Residue kind.
    pub kind: Kind,
    /// Machine holding the residue.
    pub on: String,
    /// Operation id that left it.
    pub by: String,
    /// Recorded timestamp in milliseconds since 1970.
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

#[derive(Clone, Debug)]
pub(crate) struct Settled {
    pub(crate) record: StoreRecord,
    pub(crate) left: Vec<Leftover>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Caller {
    Move,
    Remove,
}

/// Decoded `leftovers` entries on `record`.
pub fn leftovers(record: &StoreRecord) -> Vec<Leftover> {
    match record.field(LEFTOVERS) {
        Some(SdkValue::List(items)) => items.iter().filter_map(Leftover::from_record).collect(),
        _ => Vec::new(),
    }
}

fn with_leftovers(record: StoreRecord, items: &[Leftover]) -> StoreRecord {
    if items.is_empty() {
        record.without(LEFTOVERS)
    } else {
        let list = items.iter().map(Leftover::to_record).collect();
        record.with(LEFTOVERS, SdkValue::List(list))
    }
}

/// Appends `item` unless `(kind, on, by)` is already recorded.
pub(crate) fn add_leftover(record: StoreRecord, item: Leftover) -> StoreRecord {
    let mut items = leftovers(&record);
    if !items.iter().any(|existing| {
        existing.kind == item.kind && existing.on == item.on && existing.by == item.by
    }) {
        items.push(item);
    }
    with_leftovers(record, &items)
}

pub(crate) fn remove_leftover(record: StoreRecord, by: &str) -> StoreRecord {
    let mut items = leftovers(&record);
    let before = items.len();
    items.retain(|item| item.by != by);
    if items.len() == before {
        record
    } else {
        with_leftovers(record, &items)
    }
}

fn decide(record: &StoreRecord, op: &Op) -> Result<Option<Settled>> {
    if op.owner_alive() || op.phase() == intent::WORKER_CLOSE {
        return Ok(None);
    }
    match op.name() {
        name if intent::is_move(name) => crate::backend::sqlite::move_leftover::settle(record, op),
        _ => Ok(None),
    }
}

fn apply_locked(home: &Path, settled: Settled) -> Result<StoreRecord> {
    let mut record = settled.record.without(op::FIELD);
    for item in settled.left {
        record = add_leftover(record, item);
    }
    record.write(home)?;
    Ok(record)
}

/// Settles only dead `Stale` move intents; `Unresolved` intents stay on the
/// record until cleanup succeeds so a failed recovery keeps blocking.
fn settles_now(op: &Op, caller: Caller) -> bool {
    if op.owner_alive() || op.phase() == intent::WORKER_CLOSE {
        return false;
    }
    intent::is_move(op.name())
        && op.standing() == Standing::Stale
        && matches!(caller, Caller::Move | Caller::Remove)
}

/// Settles any dead `Stale` move intent that `caller` clears now, taking the
/// Store lock only when `decide` and record update are needed.
pub(crate) fn touch(home: &Path, store: &str, caller: Caller) -> Result<StoreRecord> {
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
    let Some(settled) = decide(&record, &op)? else {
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

fn push_pending(items: &mut Vec<Pending>, item: Pending) {
    if let Some(existing) = items.iter_mut().find(|e| e.on == item.on) {
        if existing.kind == Kind::Partial && item.kind == Kind::StoreCopy {
            *existing = item;
        }
    } else {
        items.push(item);
    }
}

fn pending_cleanups(record: &StoreRecord) -> Vec<Pending> {
    let mut items = Vec::new();
    for item in leftovers(record) {
        push_pending(
            &mut items,
            Pending {
                kind: item.kind,
                on: item.on,
                by: Some(item.by),
            },
        );
    }
    if let Some(on) = record.text("incoming_on") {
        push_pending(
            &mut items,
            Pending {
                kind: Kind::Partial,
                on: on.to_owned(),
                by: None,
            },
        );
    }
    if let Some(last) = record.field("last_transfer") {
        if last.get("retired") == Some(&SdkValue::Bool(false))
            && record.machine().ok().as_deref() == last.get_text("to")
        {
            if let Some(from) = last.get_text("from") {
                push_pending(
                    &mut items,
                    Pending {
                        kind: Kind::StoreCopy,
                        on: from.to_owned(),
                        by: None,
                    },
                );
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
    entries.retain(|e| {
        !(e.on == item.on && (item.kind == Kind::StoreCopy || e.kind == Kind::Partial))
    });
    if entries.len() != before {
        with_leftovers(record, &entries)
    } else {
        record
    }
}

/// On the host machine, a `Partial` residue only ever owns `store.sqlite.incoming`;
/// never touch `store.sqlite` itself, which may hold an unrelated file.
fn remove_local_incoming(home: &Path, store: &str) -> Result<()> {
    let mut path = paths::store_file(home, store).as_os_str().to_owned();
    path.push(".incoming");
    match std::fs::remove_file(Path::new(&path)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(failed(e)),
        _ => Ok(()),
    }
}

fn check_held(record: &StoreRecord, store: &str, held: Option<&Op>) -> Result<()> {
    match held {
        Some(h) => {
            if record.op().is_none_or(|cur| cur.id() != h.id()) {
                record.unheld()?;
                return Err(refused(
                    "Conflict",
                    format!("Store {store} changed meanwhile; nothing was deleted"),
                ));
            }
            Ok(())
        }
        None => record.unheld(),
    }
}

fn clean_items(
    home: &Path,
    store: &str,
    related: Related,
    held: Option<&Op>,
    items: &[Pending],
) -> Result<()> {
    for (idx, item) in items.iter().enumerate() {
        let last_item = idx + 1 == items.len();
        let current = StoreRecord::of(home, store)?;
        check_held(&current, store, held)?;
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
        let mut op = Op::begin(intent::MOVE, "retire", args)?;
        if held.is_some_and(Op::uncertain) {
            op = op.as_uncertain();
        }
        begin(home, store, &op, related, |now| {
            check_held(now, store, held)?;
            let still_pending = pending_cleanups(now)
                .iter()
                .any(|p| p.on == item.on && p.kind == item.kind)
                || held.is_some_and(|h| item.by.as_deref() == Some(h.id()));
            if now.machine().ok().as_deref() == Some(item.on.as_str()) || !still_pending {
                return Err(refused(
                    "Conflict",
                    format!("Store {store} changed meanwhile; nothing was deleted"),
                ));
            }
            Ok(())
        })?;
        let step_result = match (&mut executor, item.kind) {
            (Executor::Local, Kind::Partial) => remove_local_incoming(home, store),
            (Executor::Local, _) => {
                step_on(home, &mut executor, store, StoreStep::Retire).map(|_| ())
            }
            (Executor::Worker(_), _) => {
                step_on(home, &mut executor, store, StoreStep::Remove).map(|_| ())
            }
        };
        if let Err(refusal) = step_result {
            ended(home, store, &op, "retire", &refusal, false, held);
            return Err(refusal);
        }
        let _store = store::lock(home, store)?;
        let mut now = StoreRecord::of(home, store)?;
        if now.op().is_some_and(|cur| cur.id() == op.id()) {
            now = match (held, last_item) {
                (Some(h), false) => now.with(op::FIELD, h.to_record().clone()),
                _ => now.without(op::FIELD),
            };
        }
        now = remove_pending_entry(now, item);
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

/// Deletes recorded leftover bytes on `store`; fails without changing `op` when
/// no cleanup could run.
pub(crate) fn clean(home: &Path, store: &str, related: Related) -> Result<()> {
    let initial = StoreRecord::of(home, store)?;
    initial.unheld()?;
    let items = pending_cleanups(&initial);
    clean_items(home, store, related, None, &items)
}

/// Cleans leftovers implied by an `Unresolved` move `held` before dropping `op`,
/// so any failure leaves `held` intact on the record.
pub(crate) fn clean_unresolved(
    home: &Path,
    store: &str,
    held: &Op,
    settled: Settled,
    related: Related,
) -> Result<()> {
    let initial = StoreRecord::of(home, store)?;
    check_held(&initial, store, Some(held))?;
    let mut items = pending_cleanups(&initial);
    for item in &settled.left {
        push_pending(
            &mut items,
            Pending {
                kind: item.kind,
                on: item.on.clone(),
                by: Some(item.by.clone()),
            },
        );
    }
    if items.is_empty() {
        let _store = store::lock(home, store)?;
        let current = StoreRecord::of(home, store)?;
        if current.op().is_none_or(|cur| cur.id() != held.id()) {
            return Ok(());
        }
        apply_locked(home, settled)?;
        return Ok(());
    }
    clean_items(home, store, related, Some(held), &items)
}
