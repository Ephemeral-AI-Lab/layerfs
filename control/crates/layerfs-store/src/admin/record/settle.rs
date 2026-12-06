//! Settle and lazy leftover cleanup for Store operations: decides dead intents
//! from record, compaction status, or local file truth (`backup.restore` reads
//! the local Store catalog when installed), and cleans non-compaction leftovers
//! in maintenance calls.
use crate::admin::record::intent;
use crate::admin::record::store::{self, StoreRecord};
use crate::admin::route::executor::{self, Executor};
use crate::backend::sqlite::family::{ended, step_on};
use crate::backend::sqlite::step_request::StoreStep;
use crate::data::project::record::restored::Records;
use crate::Related;
use layerfs_home::disk::{self, paths, with_field};
use layerfs_home::record::intent::{self as op, Op};
use layerfs_home::reply::outcome::{failed, refused};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;
use std::sync::atomic::AtomicBool;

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
    /// Interrupted `project.init` worker staging copy (`incoming/init-<id>`).
    InitStaged,
}

impl Kind {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::StoreCopy => "store_copy",
            Self::Partial => "partial",
            Self::BackupStaged => "backup_staged",
            Self::RestoreStaging => "restore_staging",
            Self::Compaction => "compaction",
            Self::InitStaged => "init_staged",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "store_copy" => Some(Self::StoreCopy),
            "partial" => Some(Self::Partial),
            "backup_staged" => Some(Self::BackupStaged),
            "restore_staging" => Some(Self::RestoreStaging),
            "compaction" => Some(Self::Compaction),
            "init_staged" => Some(Self::InitStaged),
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

    pub(super) fn from_record(value: &SdkValue) -> Option<Self> {
        Some(Self {
            kind: Kind::parse(value.get_text("kind")?)?,
            on: value.get_text("on")?.to_owned(),
            by: value.get_text("by")?.to_owned(),
            at: value.get_int("at").unwrap_or(0),
        })
    }
}

/// Decision produced by settling a dead operation outside the Store lock.
#[doc(hidden)]
pub struct Settled {
    /// Updated Store record to persist.
    pub record: StoreRecord,
    /// Leftover residue entries to record.
    pub left: Vec<Leftover>,
    /// Rebuilt project records to persist alongside the Store record.
    pub projects: Option<Records>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Caller {
    Move,
    Remove,
    Compact,
    Upgrade,
    Backup,
    Restore,
    Use,
}

pub(crate) use super::leftovers::{
    clean_init_staged, clean_init_staged_best_effort, discard_init_staged_copy, record_init_staged,
};
pub use super::leftovers::{leftovers, visible, VisibleLeftover};
/// One read-only leftover residue visible on `record`: from `leftovers`
/// (including kinds owned by other operations or future builds), a dead
/// `store.move` intent, or legacy `incoming_on` / `last_transfer`.
use super::leftovers::{raw_leftovers, with_raw_leftovers};

/// One pending leftover cleanup item derived from a Store record.
#[doc(hidden)]
#[derive(Clone, PartialEq, Eq)]
pub struct Pending {
    /// Residue kind.
    pub kind: Kind,
    /// Machine holding the residue.
    pub on: String,
    /// Operation id that recorded it, if known.
    pub by: Option<String>,
    /// Project name for `init_staged`, if known.
    pub project: Option<String>,
    /// Copy id (`incoming/init-<copy>`) for `init_staged`, if known.
    pub copy: Option<String>,
}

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
    entries.retain(|item| {
        !(item.get_text("kind") == Some(kind_name) && item.get_text("on") == Some(on))
    });
    if entries.len() != before {
        with_raw_leftovers(now, entries).write(home)?;
    }
    Ok(())
}

pub(crate) fn decide(home: &Path, record: &StoreRecord, op: &Op) -> Result<Option<Settled>> {
    if op.owner_alive() {
        return Ok(None);
    }
    if op.phase() == intent::WORKER_CLOSE {
        let released =
            crate::admin::host_worker::handoff::worker_released(home, record.name(), op)?;
        return Ok(released.then(|| Settled {
            record: record.clone(),
            left: Vec::new(),
            projects: None,
        }));
    }
    match op.name() {
        name if intent::is_move(name) => crate::backend::sqlite::move_leftover::settle(record, op),
        intent::BACKUP => crate::backup::jobs::ended::settle(record, op),
        intent::RESTORE => crate::backup::jobs::restore::settle(home, record, op),
        intent::COMPACT => crate::admin::maintenance::compact::settle(home, record, op),
        intent::UPGRADE => crate::admin::maintenance::upgrade::settle(record, op),
        _ => Ok(Some(Settled {
            record: record.clone(),
            left: Vec::new(),
            projects: None,
        })),
    }
}

/// Applies an out-of-lock settlement decision under the Store lock while `id`
/// still matches, returning the current record unchanged if re-decision yields `None`.
#[doc(hidden)]
pub fn apply_settled(
    home: &Path,
    store: &str,
    id: &str,
    before: &StoreRecord,
    settled: Settled,
) -> Result<StoreRecord> {
    apply_settled_stoppable(home, store, id, before, settled, None)
}

pub(crate) fn apply_settled_stoppable(
    home: &Path,
    store: &str,
    id: &str,
    before: &StoreRecord,
    settled: Settled,
    stop: Option<&AtomicBool>,
) -> Result<StoreRecord> {
    let _store = store::lock_stoppable(home, store, stop)?;
    let current = StoreRecord::of(home, store)?;
    let Some(cur_op) = current.op().filter(|cur| cur.id() == id) else {
        return Ok(current);
    };
    if cur_op.owner_alive() {
        return Ok(current);
    }
    if cur_op.phase() == intent::WORKER_CLOSE
        && !crate::admin::host_worker::handoff::worker_released(home, store, &cur_op)?
    {
        return Ok(current);
    }
    let (record, left) = if current.to_record() == before.to_record() {
        (settled.record, settled.left)
    } else {
        let fresh = match cur_op.name() {
            intent::COMPACT | intent::RESTORE => None,
            intent::BACKUP => crate::backup::jobs::ended::settle(&current, &cur_op)?,
            name if intent::is_move(name) => {
                crate::backend::sqlite::move_leftover::settle(&current, &cur_op)?
            }
            intent::UPGRADE => crate::admin::maintenance::upgrade::settle(&current, &cur_op)?,
            _ => Some(Settled {
                record: current.clone(),
                left: Vec::new(),
                projects: None,
            }),
        };
        let Some(s) = fresh else {
            return Ok(current);
        };
        (s.record, s.left)
    };
    apply_locked_record(home, &cur_op, record, left, None)
}

fn apply_locked(home: &Path, op: &Op, settled: Settled) -> Result<StoreRecord> {
    apply_locked_record(home, op, settled.record, settled.left, settled.projects)
}

fn apply_locked_record(
    home: &Path,
    settled_op: &Op,
    record: StoreRecord,
    left: Vec<Leftover>,
    projects: Option<Records>,
) -> Result<StoreRecord> {
    if let Some(projects) = projects {
        projects.write(home)?;
    }
    let settled_op = record
        .op()
        .filter(|op| op.id() == settled_op.id())
        .unwrap_or_else(|| settled_op.clone());
    let mut record = record.settle_op_as(&settled_op, "stopped", layerfs_home::disk::now_ms());
    for item in left {
        record = add_leftover(record, item);
    }
    record.write(home)?;
    Op::clear_ended_in_process(settled_op.id());
    Ok(record)
}

/// Settles any dead Store `op` (whether `Stale` or `uncertain: true`) into
/// `last_op { name, phase, at, outcome: "stopped" }` plus any implied leftovers.
/// A `WORKER_CLOSE` fence settles only once `worker_released` is proven.
fn settles_now(op: &Op, _caller: Caller) -> bool {
    !op.owner_alive()
}

/// Settles any dead Store `op` on `store` under the Store's lock when an
/// operation takes or uses the Store's record.
pub fn settle_dead(home: &Path, store: &str) -> Result<Option<StoreRecord>> {
    let Some(record) = StoreRecord::read(home, store)? else {
        return Ok(None);
    };
    if record.op().is_none_or(|op| op.owner_alive()) {
        return Ok(Some(record));
    }
    touch(home, store, Caller::Use).map(Some)
}

/// Settles any dead intent that `caller` clears now, deciding outside the
/// Store lock (because compaction status may query a worker) and applying under
/// the Store lock only while `op.id()` still matches; `backup.restore` takes
/// the home lock before the Store lock because settling it may write project
/// records.
pub(crate) fn touch(home: &Path, store: &str, caller: Caller) -> Result<StoreRecord> {
    touch_stoppable(home, store, caller, None)
}

pub(crate) fn touch_stoppable(
    home: &Path,
    store: &str,
    caller: Caller,
    stop: Option<&AtomicBool>,
) -> Result<StoreRecord> {
    let record = StoreRecord::of(home, store)?;
    let Some(op) = record.op() else {
        return Ok(record);
    };
    if !settles_now(&op, caller) {
        return Ok(record);
    }
    if op.name() == intent::RESTORE {
        let _home = layerfs_home::lock::home::take_stoppable(home, stop)?;
        let _store = store::lock_stoppable(home, store, stop)?;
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
        return apply_locked(home, &cur_op, settled);
    }
    let Some(settled) = decide(home, &record, &op)? else {
        return Ok(record);
    };
    apply_settled_stoppable(home, store, op.id(), &record, settled, stop)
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

fn same_pending(a: &Pending, b: &Pending) -> bool {
    if a.on != b.on {
        return false;
    }
    if a.kind == Kind::InitStaged && b.kind == Kind::InitStaged {
        return a.copy == b.copy;
    }
    same_residue_group(a.kind, b.kind)
}

fn push_pending(items: &mut Vec<Pending>, item: Pending) {
    if item.kind == Kind::Compaction {
        return;
    }
    if let Some(existing) = items.iter_mut().find(|e| same_pending(e, &item)) {
        if existing.kind == Kind::Partial && item.kind == Kind::StoreCopy {
            *existing = item;
        }
    } else {
        items.push(item);
    }
}

pub(super) fn pending_cleanups(record: &StoreRecord) -> Vec<Pending> {
    let mut items = Vec::new();
    for entry in record.leftovers() {
        let Some(kind) = Kind::parse(&entry.kind) else {
            continue;
        };
        push_pending(
            &mut items,
            Pending {
                kind,
                on: entry.on,
                by: (!entry.by.is_empty()).then_some(entry.by),
                project: entry.project,
                copy: entry.copy,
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
                project: None,
                copy: None,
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
                        project: None,
                        copy: None,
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

pub(super) fn remove_pending_entry(record: StoreRecord, item: &Pending) -> StoreRecord {
    let mut entries = raw_leftovers(&record);
    let before = entries.len();
    entries.retain(|entry| {
        let Some(kind) = entry.get_text("kind").and_then(Kind::parse) else {
            return true;
        };
        let Some(on) = entry.get_text("on") else {
            return true;
        };
        if kind == Kind::InitStaged && item.kind == Kind::InitStaged {
            return !(on == item.on && entry.get_text("copy") == item.copy.as_deref());
        }
        !(on == item.on
            && (kind == item.kind || (item.kind == Kind::StoreCopy && kind == Kind::Partial)))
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

/// Cleans pending leftover `items`, verifying `held` (or unheld) before each step.
#[doc(hidden)]
pub fn clean_items(
    home: &Path,
    store: &str,
    _related: Related,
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
        if item.kind == Kind::InitStaged {
            if let (Some(project), Some(copy)) = (item.project.as_deref(), item.copy.as_deref()) {
                discard_init_staged_copy(home, store, project, &item.on, copy)?;
            }
            let _home = layerfs_home::lock::home::take(home)?;
            let _store = store::lock(home, store)?;
            let mut now = StoreRecord::of(home, store)?;
            check_held(&now, store, held)?;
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
        {
            // Serialize against concurrent Store moves/restores without checking active-machine
            // leases/Sandboxes, since leftover bytes live on an inactive machine.
            let _store = store::lock(home, store)?;
            let now = StoreRecord::of(home, store)?;
            now.admit_machine(home)?;
            check_held(&now, store, held)?;
            let still_pending = pending_cleanups(&now)
                .iter()
                .any(|p| p.on == item.on && p.kind == item.kind)
                || held.is_some_and(|h| item.by.as_deref() == Some(h.id()));
            if now.machine().ok().as_deref() == Some(item.on.as_str()) || !still_pending {
                return Err(refused(
                    "Conflict",
                    format!("Store {store} changed meanwhile; nothing was deleted"),
                ));
            }
            now.with(op::FIELD, op.to_record().clone()).write(home)?;
        }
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

/// Best-effort cleanup of recorded leftover bytes on `store`: skips entries
/// whose machine cannot currently be reached and keeps them for the next call
/// or doctor, propagating only stop requests and active Store holds.
pub fn clean_best_effort(home: &Path, store: &str) -> Result<()> {
    clean_best_effort_matching(home, store, |_| true)
}

/// Like [`clean_best_effort`], skipping `BackupStaged` for callers that already hold `Creating`.
pub(crate) fn clean_non_backup_best_effort(home: &Path, store: &str) -> Result<()> {
    clean_best_effort_matching(home, store, |item| item.kind != Kind::BackupStaged)
}

/// Best-effort dead-intent settlement and leftover cleanup run before `store.doctor`.
pub fn doctor_clean(home: &Path, store: &str, stop: Option<&AtomicBool>) {
    let Ok(Some(record)) = StoreRecord::read(home, store) else {
        return;
    };
    let needs_touch = record.op().is_some_and(|op| !op.owner_alive());
    let has_leftovers = !pending_cleanups(&record).is_empty();
    if !needs_touch && !has_leftovers {
        return;
    }
    if needs_touch {
        let _ = touch_stoppable(home, store, Caller::Use, stop);
    }
    let _ = clean_best_effort(home, store);
    let _ = clean_init_staged_best_effort(home, store);
}

fn clean_best_effort_matching(
    home: &Path,
    store: &str,
    keep: impl Fn(&Pending) -> bool,
) -> Result<()> {
    let initial = StoreRecord::of(home, store)?;
    initial.unheld()?;
    let items: Vec<Pending> = pending_cleanups(&initial)
        .into_iter()
        .filter(keep)
        .collect();
    let unused = Related {
        store_idle: |_, _| Ok(()),
        store_idle_except: None,
        can_remove_project: |_, _| Ok(()),
    };
    for item in items {
        if let Err(err) = clean_items(home, store, unused, None, std::slice::from_ref(&item)) {
            if err.code == "Stopped" {
                return Err(err);
            }
            StoreRecord::of(home, store)?.unheld()?;
        }
    }
    Ok(())
}
