//! Settle and lazy leftover cleanup for Store operations: decides dead intents
//! from record, compaction status, or local file truth (`backup.restore` reads
//! the local Store catalog when installed), and cleans non-compaction leftovers
//! in maintenance calls.
use crate::admin::record::intent;
use crate::admin::record::store::{self, StoreRecord, LEFTOVERS};
use crate::admin::route::executor::{self, Executor};
use crate::backend::sqlite::family::{begin, ended, step_on};
use crate::backend::sqlite::step_request::StoreStep;
use crate::data::project::record::restored::Records;
use crate::Related;
use layerfs_home::disk::{self, paths, with_field};
use layerfs_home::record::intent::{self as op, Op, Standing};
use layerfs_home::reply::outcome::{failed, refused};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// Kind of leftover byte residue recorded in `leftovers`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Whole Store copy (or worker folder) not named by the record.
    StoreCopy,
    /// Partial transfer file (`store.sqlite.incoming` or worker folder).
    Partial,
    /// Staged backup snapshot (`store.sqlite.backup` or `backup.staging`).
    BackupStaged,
    /// Interrupted `backup.restore` staging folder (`store/.restore-*`).
    RestoreStaging,
    /// Interrupted compaction artifacts beside the Store (`<store>.compact*`).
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

pub(crate) struct Settled {
    pub(crate) record: StoreRecord,
    pub(crate) left: Vec<Leftover>,
    pub(crate) projects: Option<Records>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Caller {
    Move,
    Remove,
    Compact,
    Upgrade,
    Backup,
    Restore,
    LiveRead,
}

/// One read-only leftover residue visible on `record`: from `leftovers`
/// (including kinds owned by other operations or future builds), a dead
/// `Stale` `store.move` intent, or legacy `incoming_on` / `last_transfer`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VisibleLeftover {
    /// Residue kind (`store_copy`, `partial`, `backup_staged`,
    /// `restore_staging`, `compaction`, or a newer build's kind).
    pub kind: String,
    /// Machine holding the residue (or `bucket`).
    pub on: String,
    /// Operation id that recorded it, if known.
    pub by: Option<String>,
    /// Recorded timestamp in milliseconds since 1970, if known.
    pub at: Option<i64>,
}

/// Read-only view of leftover residues implied by `record` without byte I/O
/// or record mutation.
pub fn visible(record: &StoreRecord) -> Vec<VisibleLeftover> {
    let op = record.op();
    let standing = op.as_ref().map(Op::standing);
    let running_id = op
        .as_ref()
        .filter(|op| op.standing() == Standing::Running)
        .map(Op::id);
    let mut items = Vec::new();
    for entry in record.leftovers() {
        if !entry.by.is_empty() && running_id == Some(entry.by.as_str()) {
            continue;
        }
        items.push(VisibleLeftover {
            kind: entry.kind,
            on: entry.on,
            by: (!entry.by.is_empty()).then_some(entry.by),
            at: Some(entry.at),
        });
    }
    if let Some(op) = op.as_ref().filter(|op| {
        op.standing() == Standing::Stale
            && !op.owner_alive()
            && op.phase() != intent::WORKER_CLOSE
            && intent::is_move(op.name())
    }) {
        if let Ok(Some(settled)) = crate::backend::sqlite::move_leftover::settle(record, op) {
            for left in settled.left {
                let kind = left.kind.as_str();
                if !items.iter().any(|e| {
                    e.kind == kind && e.on == left.on && e.by.as_deref() == Some(left.by.as_str())
                }) {
                    items.push(VisibleLeftover {
                        kind: kind.to_owned(),
                        on: left.on,
                        by: Some(left.by),
                        at: Some(left.at),
                    });
                }
            }
        }
    }
    if standing != Some(Standing::Running) && standing != Some(Standing::Unresolved) {
        if let Some(on) = record.text("incoming_on") {
            let kind = Kind::Partial.as_str();
            if !items.iter().any(|e| e.kind == kind && e.on == on) {
                items.push(VisibleLeftover {
                    kind: kind.to_owned(),
                    on: on.to_owned(),
                    by: None,
                    at: None,
                });
            }
        }
        if let Some(last) = record.field("last_transfer") {
            if last.get("retired") == Some(&SdkValue::Bool(false))
                && record.machine().ok().as_deref() == last.get_text("to")
            {
                if let Some(from) = last.get_text("from") {
                    let kind = Kind::StoreCopy.as_str();
                    if !items.iter().any(|e| e.kind == kind && e.on == from) {
                        items.push(VisibleLeftover {
                            kind: kind.to_owned(),
                            on: from.to_owned(),
                            by: None,
                            at: None,
                        });
                    }
                }
            }
        }
    }
    items
}

/// Decoded `leftovers` entries on `record`.
pub fn leftovers(record: &StoreRecord) -> Vec<Leftover> {
    match record.field(LEFTOVERS) {
        Some(SdkValue::List(items)) => items.iter().filter_map(Leftover::from_record).collect(),
        _ => Vec::new(),
    }
}

fn raw_leftovers(record: &StoreRecord) -> Vec<SdkValue> {
    match record.field(LEFTOVERS) {
        Some(SdkValue::List(items)) => items.clone(),
        _ => Vec::new(),
    }
}

fn with_raw_leftovers(record: StoreRecord, items: Vec<SdkValue>) -> StoreRecord {
    if items.is_empty() {
        record.without(LEFTOVERS)
    } else {
        record.with(LEFTOVERS, SdkValue::List(items))
    }
}

/// Appends `item` unless `(kind, on, by)` is already recorded, preserving any
/// unknown `leftovers` entries and extra fields on existing entries.
pub(crate) fn add_leftover(record: StoreRecord, item: Leftover) -> StoreRecord {
    let mut items = raw_leftovers(&record);
    let kind = item.kind.as_str();
    if !items.iter().any(|existing| {
        existing.get_text("kind") == Some(kind)
            && existing.get_text("on") == Some(item.on.as_str())
            && existing.get_text("by") == Some(item.by.as_str())
    }) {
        items.push(item.to_record());
    }
    with_raw_leftovers(record, items)
}

pub(crate) fn remove_leftover(record: StoreRecord, by: &str) -> StoreRecord {
    let mut items = raw_leftovers(&record);
    let before = items.len();
    items.retain(|item| item.get_text("by") != Some(by));
    if items.len() == before {
        record
    } else {
        with_raw_leftovers(record, items)
    }
}

pub(crate) fn remove_kind(record: StoreRecord, kind: Kind) -> StoreRecord {
    let mut items = raw_leftovers(&record);
    let before = items.len();
    let kind_name = kind.as_str();
    items.retain(|item| item.get_text("kind") != Some(kind_name));
    if items.len() == before {
        record
    } else {
        with_raw_leftovers(record, items)
    }
}

pub(crate) fn remove_backup_staged(home: &Path, store: &str, on: &str) -> Result<()> {
    let _store = store::lock(home, store)?;
    let now = StoreRecord::of(home, store)?;
    let mut entries = raw_leftovers(&now);
    let before = entries.len();
    let kind_name = Kind::BackupStaged.as_str();
    entries.retain(|item| !(item.get_text("kind") == Some(kind_name) && item.get_text("on") == Some(on)));
    if entries.len() != before {
        with_raw_leftovers(now, entries).write(home)?;
    }
    Ok(())
}

pub(crate) fn decide(home: &Path, record: &StoreRecord, op: &Op) -> Result<Option<Settled>> {
    if op.owner_alive() || op.phase() == intent::WORKER_CLOSE {
        return Ok(None);
    }
    match op.name() {
        name if intent::is_move(name) => crate::backend::sqlite::move_leftover::settle(record, op),
        intent::BACKUP => crate::backup::jobs::ended::settle(record, op),
        intent::RESTORE => crate::backup::jobs::restore::settle(home, record, op),
        intent::COMPACT => crate::admin::maintenance::compact::settle(home, record, op),
        intent::UPGRADE => crate::admin::maintenance::upgrade::settle(record, op),
        _ => Ok(None),
    }
}

fn apply_settled(
    home: &Path,
    store: &str,
    id: &str,
    before: &StoreRecord,
    settled: Settled,
) -> Result<StoreRecord> {
    let _store = store::lock(home, store)?;
    let current = StoreRecord::of(home, store)?;
    let Some(cur_op) = current.op().filter(|cur| cur.id() == id) else {
        return Ok(current);
    };
    if cur_op.owner_alive() || cur_op.phase() == intent::WORKER_CLOSE {
        return Ok(current);
    }
    let (record, left) = if current.to_record() == before.to_record() {
        (settled.record, settled.left)
    } else {
        let fresh = match cur_op.name() {
            intent::BACKUP => crate::backup::jobs::ended::settle(&current, &cur_op)?,
            name if intent::is_move(name) => {
                crate::backend::sqlite::move_leftover::settle(&current, &cur_op)?
            }
            intent::UPGRADE => crate::admin::maintenance::upgrade::settle(&current, &cur_op)?,
            _ => None,
        };
        let Some(s) = fresh else {
            return Ok(current);
        };
        (s.record, s.left)
    };
    apply_locked_record(home, record, left, None)
}

fn apply_locked(home: &Path, settled: Settled) -> Result<StoreRecord> {
    apply_locked_record(home, settled.record, settled.left, settled.projects)
}

fn apply_locked_record(
    home: &Path,
    record: StoreRecord,
    left: Vec<Leftover>,
    projects: Option<Records>,
) -> Result<StoreRecord> {
    if let Some(projects) = projects {
        projects.write(home)?;
    }
    let mut record = record.without(op::FIELD);
    for item in left {
        record = add_leftover(record, item);
    }
    record.write(home)?;
    Ok(record)
}

/// Settles only dead intents whose caller clears them in step 2; `Unresolved`
/// intents stay on the record until their own clearing call runs.
fn settles_now(op: &Op, caller: Caller) -> bool {
    if op.owner_alive() || op.phase() == intent::WORKER_CLOSE {
        return false;
    }
    let standing = op.standing();
    match op.name() {
        name if intent::is_move(name) => {
            standing == Standing::Stale
                && matches!(
                    caller,
                    Caller::Move
                        | Caller::Remove
                        | Caller::Compact
                        | Caller::Upgrade
                        | Caller::Backup
                )
        }
        intent::BACKUP => match standing {
            Standing::Stale => true,
            Standing::Unresolved => matches!(caller, Caller::Backup | Caller::LiveRead),
            Standing::Running => false,
        },
        intent::RESTORE => match standing {
            Standing::Running => false,
            Standing::Stale => matches!(
                caller,
                Caller::Restore | Caller::Move | Caller::Remove | Caller::LiveRead
            ),
            Standing::Unresolved => caller == Caller::LiveRead,
        },
        intent::COMPACT => caller == Caller::Compact,
        intent::UPGRADE => {
            standing == Standing::Stale
                && matches!(
                    caller,
                    Caller::Move
                        | Caller::Remove
                        | Caller::Compact
                        | Caller::Upgrade
                        | Caller::Backup
                )
        }
        _ => false,
    }
}

/// Settles any dead intent that `caller` clears now, deciding outside the
/// Store lock (because compaction status may query a worker) and applying under
/// the Store lock only while `op.id()` still matches; `backup.restore` takes
/// the home lock before the Store lock because settling it may write project
/// records.
pub(crate) fn touch(home: &Path, store: &str, caller: Caller) -> Result<StoreRecord> {
    let record = StoreRecord::of(home, store)?;
    let Some(op) = record.op() else {
        return Ok(record);
    };
    if !settles_now(&op, caller) {
        return Ok(record);
    }
    if op.name() == intent::RESTORE {
        let _home = layerfs_home::lock::home::take(home)?;
        let _store = store::lock(home, store)?;
        let current = StoreRecord::of(home, store)?;
        let Some(cur_op) = current
            .op()
            .filter(|cur| cur.id() == op.id() && settles_now(cur, caller))
        else {
            return Ok(current);
        };
        let Some(settled) = decide(home, &current, &cur_op)? else {
            return Ok(current);
        };
        return apply_locked(home, settled);
    }
    let Some(settled) = decide(home, &record, &op)? else {
        return Ok(record);
    };
    apply_settled(home, store, op.id(), &record, settled)
}

#[derive(Clone, PartialEq, Eq)]
struct Pending {
    kind: Kind,
    on: String,
    by: Option<String>,
}

fn same_residue_group(a: Kind, b: Kind) -> bool {
    matches!(
        (a, b),
        (
            Kind::StoreCopy | Kind::Partial,
            Kind::StoreCopy | Kind::Partial
        ) | (Kind::BackupStaged, Kind::BackupStaged)
            | (Kind::RestoreStaging, Kind::RestoreStaging)
            | (Kind::Compaction, Kind::Compaction)
    )
}

fn push_pending(items: &mut Vec<Pending>, item: Pending) {
    if item.kind == Kind::Compaction {
        return;
    }
    if let Some(existing) = items
        .iter_mut()
        .find(|e| e.on == item.on && same_residue_group(e.kind, item.kind))
    {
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
    let mut entries = raw_leftovers(&record);
    let before = entries.len();
    entries.retain(|entry| {
        let Some(kind) = entry.get_text("kind").and_then(Kind::parse) else {
            return true;
        };
        let Some(on) = entry.get_text("on") else {
            return true;
        };
        !(on == item.on && (kind == item.kind || (item.kind == Kind::StoreCopy && kind == Kind::Partial)))
    });
    if entries.len() != before {
        with_raw_leftovers(record, entries)
    } else {
        record
    }
}

/// Removes local `backup.staging` and runs `StoreStep::Unstage` on `on`
/// (reusing `executor` when supplied), logging swept or failed paths to
/// `sweep.jsonl`.
pub(crate) fn unstage_backup(
    home: &Path,
    store: &str,
    on: &str,
    executor: Option<&mut Executor>,
) -> Result<()> {
    let fetched = paths::store_dir(home, store).join("backup.staging");
    match std::fs::remove_file(&fetched) {
        Ok(()) => disk::log_swept(home, "backup_staging", &fetched, &Ok(None)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            disk::log_swept(home, "backup_staging", &fetched, &Err(e.to_string()));
            return Err(failed(e));
        }
    }
    let mut owned;
    let exec = match executor {
        Some(exec) => exec,
        None => {
            owned = executor::on_machine(home, on)?;
            if let Executor::Worker(worker) = &mut owned {
                worker.ready()?;
            }
            &mut owned
        }
    };
    let staged_label = match exec {
        Executor::Local => {
            let mut path = paths::store_file(home, store).into_os_string();
            path.push(".backup");
            std::path::PathBuf::from(path)
        }
        Executor::Worker(_) => {
            std::path::PathBuf::from(format!("store/{store}/store.sqlite.backup on machine {on}"))
        }
    };
    match step_on(home, exec, store, StoreStep::Unstage) {
        Ok(out) => {
            if out.get_bool("removed") {
                disk::log_swept(home, "backup_staging", &staged_label, &Ok(None));
            }
            Ok(())
        }
        Err(refusal) => {
            disk::log_swept(
                home,
                "backup_staging",
                &staged_label,
                &Err(refusal.message.clone()),
            );
            Err(refusal)
        }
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
        if item.kind == Kind::BackupStaged {
            let _creating = crate::backup::jobs::create::Creating::take(home, store)?;
            unstage_backup(home, store, &item.on, None)?;
            drop(_creating);
            let _store = store::lock(home, store)?;
            let mut now = StoreRecord::of(home, store)?;
            if last_item && held.is_some_and(|h| now.op().is_some_and(|cur| cur.id() == h.id())) {
                now = now.without(op::FIELD);
            }
            now = remove_pending_entry(now, item);
            now.write(home)?;
            continue;
        }
        if item.kind == Kind::RestoreStaging {
            let _home = layerfs_home::lock::home::take(home)?;
            let _store = store::lock(home, store)?;
            let mut now = StoreRecord::of(home, store)?;
            check_held(&now, store, held)?;
            crate::backup::jobs::restore::sweep(&home.join("store"));
            if last_item && held.is_some_and(|h| now.op().is_some_and(|cur| cur.id() == h.id())) {
                now = now.without(op::FIELD);
            }
            now = remove_pending_entry(now, item);
            now.write(home)?;
            continue;
        }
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

/// Deletes recorded `RestoreStaging` leftovers on `store`, leaving remote move
/// residues (`StoreCopy`, `Partial`) for `store.move` / `store.remove`.
pub(crate) fn clean_restore(home: &Path, store: &str, related: Related) -> Result<()> {
    let initial = StoreRecord::of(home, store)?;
    initial.unheld()?;
    let items: Vec<Pending> = pending_cleanups(&initial)
        .into_iter()
        .filter(|item| item.kind == Kind::RestoreStaging)
        .collect();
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

#[cfg(test)]
mod lp224_fix1_stale_settle {
    use super::*;
    use crate::admin::record::store::StoreRecord;
    use layerfs_home::disk::{self, paths, write_entity};
    use layerfs_protocol::sdk::SdkValue;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn new_home(tag: &str) -> std::path::PathBuf {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("layerfs-settle-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        disk::open(&root).unwrap();
        root
    }

    fn dead_compact_op(id: &str) -> SdkValue {
        SdkValue::map([
            ("id", SdkValue::text(id)),
            ("name", SdkValue::text(intent::COMPACT)),
            ("phase", SdkValue::text("build")),
            ("args", SdkValue::map([])),
            ("owner", SdkValue::map([("pid", SdkValue::Int(0))])),
            ("started", SdkValue::Int(1)),
            ("updated", SdkValue::Int(1)),
            ("uncertain", SdkValue::Bool(false)),
        ])
    }

    fn compaction_leftovers(record: &StoreRecord) -> usize {
        leftovers(record)
            .into_iter()
            .filter(|item| item.kind == Kind::Compaction)
            .count()
    }

    #[test]
    fn stale_settled_leftover_is_not_applied_to_a_changed_record() {
        let home = new_home("changed-record");
        let store = "shop";
        let raw = SdkValue::map([
            ("name", SdkValue::text(store)),
            ("kind", SdkValue::text("sqlite")),
            ("machine", SdkValue::text(layerfs_home::names::HOST_MACHINE)),
            ("op", dead_compact_op("op-compact")),
        ]);
        write_entity(&paths::store_record(&home, store), &raw).unwrap();

        // 锁外判定读到的记录（还没有另一个写者加的 `note`）。
        let decided_on = StoreRecord::of(&home, store).unwrap();
        // 判定之后、拿到 store 锁之前，另一个写者改了记录。
        let changed = decided_on
            .clone()
            .with("note", SdkValue::text("other writer"));
        changed.write(&home).unwrap();

        let settled = Settled {
            record: decided_on.clone().without(op::FIELD),
            left: vec![Leftover {
                kind: Kind::Compaction,
                on: "box".to_owned(),
                by: "op-compact".to_owned(),
                at: 7,
            }],
            projects: None,
        };
        let applied = apply_settled(&home, store, "op-compact", &decided_on, settled).unwrap();

        assert_eq!(
            compaction_leftovers(&applied),
            0,
            "the out-of-lock decision's compaction leftover was written to the changed record: {:?}",
            applied.to_record()
        );
        let on_disk = StoreRecord::of(&home, store).unwrap();
        assert_eq!(
            compaction_leftovers(&on_disk),
            0,
            "the out-of-lock decision's compaction leftover reached the Store's record file: {:?}",
            on_disk.to_record()
        );
        assert_eq!(
            on_disk.op().map(|held| held.id().to_owned()),
            Some("op-compact".to_owned()),
            "the undecided operation was dropped without an in-lock decision: {:?}",
            on_disk.to_record()
        );
        assert_eq!(
            on_disk.text("note"),
            Some("other writer"),
            "the other writer's change was overwritten: {:?}",
            on_disk.to_record()
        );
        let _ = std::fs::remove_dir_all(&home);
    }
}

#[cfg(test)]
mod lp224_fix1_restore_refusal {
    use super::*;
    use crate::Related;
    use layerfs_home::disk::{self, paths, write_entity};
    use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn new_home(tag: &str) -> PathBuf {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("layerfs-settle-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        disk::open(&root).unwrap();
        root
    }

    fn unused(_home: &Path, _name: &str) -> std::result::Result<(), SdkRefusal> {
        Ok(())
    }

    fn related() -> Related {
        Related {
            store_idle: unused,
            store_idle_except: None,
            can_remove_project: unused,
        }
    }

    fn dead_move_op() -> SdkValue {
        SdkValue::map([
            ("id", SdkValue::text("op-move-1")),
            ("name", SdkValue::text("store.move")),
            ("phase", SdkValue::text("retire")),
            (
                "args",
                SdkValue::map([
                    ("from", SdkValue::text("box")),
                    ("to", SdkValue::text(layerfs_home::names::HOST_MACHINE)),
                ]),
            ),
            ("owner", SdkValue::map([("pid", SdkValue::Int(0))])),
            ("started", SdkValue::Int(1)),
            ("updated", SdkValue::Int(1)),
            ("uncertain", SdkValue::Bool(false)),
        ])
    }

    /// One record's bytes, exactly as the home writes them.
    fn record_bytes(home: &Path, value: &SdkValue) -> String {
        let scratch = home.join("scratch-record.json");
        write_entity(&scratch, value).unwrap();
        std::fs::read_to_string(&scratch).unwrap()
    }

    /// Hands `text` to the reader of the FIFO at `path`: the write-open waits
    /// (bounded) for that reader to open, so the content is served to exactly
    /// the read it belongs to.
    fn serve(path: &Path, text: &str) {
        let until = Instant::now() + Duration::from_secs(10);
        let mut writer = loop {
            match OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(path)
            {
                Ok(file) => break file,
                Err(error) if error.raw_os_error() == Some(libc::ENXIO) => {
                    assert!(
                        Instant::now() < until,
                        "no read of {} arrived",
                        path.display()
                    );
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("open {} for writing: {error}", path.display()),
            }
        };
        writer.write_all(text.as_bytes()).unwrap();
    }

    #[test]
    fn restore_staging_refusal_deletes_nothing() {
        let home = new_home("restore-refusal");
        let store = "shop";
        disk::private_dir(&paths::store_dir(&home, store)).unwrap();
        let record = paths::store_record(&home, store);
        nix::unistd::mkfifo(
            &record,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();

        // 一个 `restore::sweep` 会删掉的 staging 目录。
        let staging = home.join("store").join(".restore-fixture");
        disk::private_dir(&staging).unwrap();
        std::fs::write(staging.join("lock"), b"").unwrap();
        std::fs::write(staging.join("store.sqlite"), b"staged").unwrap();

        let held = dead_move_op();
        let record_with_op = SdkValue::map([
            ("v", SdkValue::Int(1)),
            ("name", SdkValue::text(store)),
            ("kind", SdkValue::text("sqlite")),
            ("machine", SdkValue::text(layerfs_home::names::HOST_MACHINE)),
            ("op", held.clone()),
        ]);
        // 判定之后，另一个写者清掉了 op，记录里已经没有它。
        let record_without_op = SdkValue::map([
            ("v", SdkValue::Int(1)),
            ("name", SdkValue::text(store)),
            ("kind", SdkValue::text("sqlite")),
            ("machine", SdkValue::text(layerfs_home::names::HOST_MACHINE)),
        ]);
        let first = record_bytes(&home, &record_with_op);

        let caller_home = home.clone();
        let caller_op = Op::decode(&held).unwrap();
        let items = [Pending {
            kind: Kind::RestoreStaging,
            on: "box".to_owned(),
            by: Some("op-move-1".to_owned()),
        }];
        let worker = std::thread::spawn(move || {
            clean_items(&caller_home, "shop", related(), Some(&caller_op), &items)
        });

        // 第一次读（循环顶部、无锁）打开 FIFO 后就拿到旧记录；此时把记录换成
        // 另一个写者写好的新记录，分支里持锁的第二次读读到的就是它。
        serve(&record, &first);
        std::fs::remove_file(&record).unwrap();
        write_entity(&record, &record_without_op).unwrap();
        let out = worker.join().unwrap();

        let refusal = out.expect_err("a record changed meanwhile must be refused");
        assert_eq!(refusal.code, "Conflict", "{}", refusal.message);
        assert!(
            refusal.message.contains("nothing was deleted"),
            "{}",
            refusal.message
        );
        assert!(
            staging.is_dir(),
            "the refusal said nothing was deleted, but the staging folder was swept"
        );
        let _ = std::fs::remove_file(&record);
        let _ = std::fs::remove_dir_all(&home);
    }
}
