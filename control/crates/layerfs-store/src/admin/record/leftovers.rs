//! A Store's `leftovers`: what an ended operation left on a machine the
//! record no longer needs. The read-only view (`visible`, `leftovers`), the
//! worker `init_staged` record (#225 Step 7), and the one cleanup every
//! maintenance call runs ([`clean`], stopfix J2).
use crate::admin::host_worker::handoff::{self, Worker};
use crate::admin::record::intent;
use crate::admin::record::settle::{self, Kind, Leftover};
use crate::admin::record::store::{self, StoreRecord, LEFTOVERS};
use crate::admin::route::executor::{self, Executor};
use crate::backend::sqlite::family::{ended, step, step_on};
use crate::backend::sqlite::step_request::{StepFrame, StoreStep};
use crate::Related;
use layerfs_home::disk::{self, paths, with_field};
use layerfs_home::record::intent::{self as op, Op};
use layerfs_home::record::settle::Decision;
use layerfs_home::reply::outcome::{failed, refused, stopped};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

type Result<T> = std::result::Result<T, SdkRefusal>;

/// One leftover residue visible read-only to diagnostics (`store.doctor` /
/// `home.doctor`) before a later maintenance or project call cleans it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VisibleLeftover {
    /// Residue kind (`store_copy`, `partial`, `backup_staged`,
    /// `restore_staging`, `compaction`, `init_staged`, or a newer build's kind).
    pub kind: String,
    /// Machine holding the residue (or `bucket`).
    pub on: String,
    /// Operation id that recorded it, if known.
    pub by: Option<String>,
    /// Recorded timestamp in milliseconds since 1970, if known.
    pub at: Option<i64>,
    /// Project name for `init_staged`, if known.
    pub project: Option<String>,
    /// Copy id (`incoming/init-<copy>`) for `init_staged`, if known.
    pub copy: Option<String>,
    /// Recorded byte size, if known.
    pub bytes: Option<i64>,
}

/// Read-only view of leftover residues implied by `record` without byte I/O
/// or record mutation.
pub fn visible(record: &StoreRecord) -> Vec<VisibleLeftover> {
    let op = record.op();
    let running_id = op.as_ref().filter(|op| op.owner_alive()).map(Op::id);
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
            project: entry.project,
            copy: entry.copy,
            bytes: entry.bytes,
        });
    }
    if let Some(op) = op.as_ref().filter(|op| {
        running_id.is_none() && op.phase() != intent::WORKER_CLOSE && intent::is_move(op.name())
    }) {
        if let Ok(Decision::Before(settled) | Decision::After(settled)) =
            crate::backend::sqlite::move_leftover::settle(record, op)
        {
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
                        project: None,
                        copy: None,
                        bytes: None,
                    });
                }
            }
        }
    }
    if running_id.is_none() {
        for (kind, on) in legacy_copies(record) {
            let kind = kind.as_str();
            if !items.iter().any(|e| e.kind == kind && e.on == on) {
                items.push(VisibleLeftover {
                    kind: kind.to_owned(),
                    on: on.to_owned(),
                    by: None,
                    at: None,
                    project: None,
                    copy: None,
                    bytes: None,
                });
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

pub(crate) fn raw_leftovers(record: &StoreRecord) -> Vec<SdkValue> {
    match record.field(LEFTOVERS) {
        Some(SdkValue::List(items)) => items.clone(),
        _ => Vec::new(),
    }
}

pub(crate) fn with_raw_leftovers(record: StoreRecord, items: Vec<SdkValue>) -> StoreRecord {
    let record = if items.is_empty() {
        record.without(LEFTOVERS)
    } else {
        record.with(LEFTOVERS, SdkValue::List(items))
    };
    // Old readers copy this bit verbatim. Project it only when changing
    // residue, in the same record write. Never consult it for a placed move.
    let Some(last) = record
        .field("last_transfer")
        .filter(|v| v.get("by").is_some())
    else {
        return record;
    };
    let value = retired(&record, last);
    if last.get("retired") == Some(&value) {
        return record;
    }
    let last = with_field(last.clone(), "retired", value);
    record.with("last_transfer", last)
}

/// Derive placement status from the exact source copy, even during a move.
/// Transfers predating placement IDs have only their original retirement bit.
pub(crate) fn retired(record: &StoreRecord, last: &SdkValue) -> SdkValue {
    if last.get("by").is_none() {
        return last.get("retired").cloned().unwrap_or_default();
    }
    let (Some(id), Some(from)) = (last.get_text("by"), last.get_text("from")) else {
        return SdkValue::Null;
    };
    if id.is_empty() || from.is_empty() {
        return SdkValue::Null;
    }
    let rows = match record.field(LEFTOVERS) {
        Some(SdkValue::List(rows)) => rows,
        None => return SdkValue::Bool(true),
        _ => return SdkValue::Null,
    };
    if rows.iter().any(|row| settle::is_source_copy(row, from, id)) {
        return SdkValue::Bool(false);
    }
    // A malformed row can only be ruled out by a known mismatch.
    // Missing, empty or non-text evidence cannot prove retirement.
    if rows.iter().any(|row| {
        let possible = |key: &str, expected: &str| {
            row.get_text(key)
                .is_none_or(|value| value.is_empty() || value == expected)
        };
        possible("kind", Kind::StoreCopy.as_str()) && possible("on", from) && possible("by", id)
    }) {
        return SdkValue::Null;
    }
    SdkValue::Bool(true)
}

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

fn same_pending(a: &Pending, b: &Pending) -> bool {
    if a.on != b.on {
        return false;
    }
    match (a.kind, b.kind) {
        (Kind::InitStaged, Kind::InitStaged) => a.copy == b.copy,
        (Kind::StoreCopy | Kind::Partial, Kind::StoreCopy | Kind::Partial) => {
            // The same worker can hold evidence from more than one move.
            // A bare hint must never upgrade a partial to a whole-copy proof.
            a.by == b.by
        }
        _ => a.kind == b.kind,
    }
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

pub(crate) fn pending_cleanups(record: &StoreRecord) -> Vec<Pending> {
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
    for (kind, on) in legacy_copies(record) {
        if items.iter().any(|item| item.kind == kind && item.on == on) {
            continue;
        }
        push_pending(
            &mut items,
            Pending {
                kind,
                on: on.to_owned(),
                by: None,
                project: None,
                copy: None,
            },
        );
    }
    items
}

// Compatibility hints never confer deletion authority. Prefer the original
// copy id from an explicit leftover when both formats describe the same copy.
fn legacy_copies(record: &StoreRecord) -> impl Iterator<Item = (Kind, &str)> {
    record
        .text("incoming_on")
        .map(|on| (Kind::Partial, on))
        .into_iter()
        .chain(unretired_source(record).map(|on| (Kind::StoreCopy, on)))
}

/// Only the matching installed copy was the source of this transfer.
pub(crate) fn was_source(record: &StoreRecord, item: &Pending) -> bool {
    if item.kind != Kind::StoreCopy {
        return false;
    }
    let Some(last) = record.field("last_transfer") else {
        return false;
    };
    match last.get_text("by") {
        Some(id) => {
            item.by.as_deref() == Some(id)
                && last.get_text("from") == Some(item.on.as_str())
                && record.sqlite_machine() == last.get_text("to")
        }
        None => unretired_source(record) == Some(item.on.as_str()),
    }
}

/// Older transfers without a placement ID kept a separate retirement bit.
pub(crate) fn unretired_source(record: &StoreRecord) -> Option<&str> {
    let last = record.field("last_transfer")?;
    if last.get("by").is_some()
        || last.get("retired") != Some(&SdkValue::Bool(false))
        || record.sqlite_machine()? != last.get_text("to")?
    {
        return None;
    }
    last.get_text("from")
}

pub(crate) fn remove_pending_entry(record: StoreRecord, item: &Pending) -> StoreRecord {
    let mut entries = raw_leftovers(&record);
    let before = entries.len();
    entries.retain(|entry| {
        let Some(kind) = entry.get_text("kind").and_then(Kind::parse) else {
            return true;
        };
        let Some(on) = entry.get_text("on") else {
            return true;
        };
        // A successful retire proves nothing about a different move ID.
        if matches!(kind, Kind::Partial | Kind::StoreCopy)
            && entry.get_text("by") != item.by.as_deref()
        {
            return true;
        }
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

/// Records an interrupted worker `project.init` staging copy (`incoming/init-<copy>`)
/// on Store `store`'s `leftovers` list under locks, so `store.get` and `store.doctor`
/// show it and `project.delete`, `store.compact` and `store.move` clean it lazily.
pub(crate) fn record_init_staged(
    home: &Path,
    store: &str,
    on: &str,
    by: &str,
    at: i64,
    project: &str,
    copy: &str,
) -> Result<()> {
    let _home = layerfs_home::lock::home::take(home)?;
    let _store = store::lock(home, store)?;
    let Some(record) = StoreRecord::read(home, store)? else {
        return Ok(());
    };
    let mut items = raw_leftovers(&record);
    let kind = Kind::InitStaged.as_str();
    if !items.iter().any(|existing| {
        existing.get_text("kind") == Some(kind)
            && existing.get_text("on") == Some(on)
            && existing.get_text("copy") == Some(copy)
    }) {
        items.push(SdkValue::map([
            ("kind", SdkValue::text(kind)),
            ("on", SdkValue::text(on)),
            ("by", SdkValue::text(by)),
            ("at", SdkValue::Int(at)),
            ("project", SdkValue::text(project)),
            ("copy", SdkValue::text(copy)),
        ]));
    }
    with_raw_leftovers(record, items).write(home)
}

/// Discards one staged `incoming/init-<copy>` folder copy on worker `on`,
/// returning `Ok(())` when discarded or already absent, or `Busy` when a live
/// import holds its lock.
pub(crate) fn discard_init_staged_copy(
    home: &Path,
    store: &str,
    project: &str,
    on: &str,
    copy: &str,
) -> Result<()> {
    let mut exec = executor::on_machine(home, on)?;
    let Executor::Worker(worker) = &mut exec else {
        return Ok(());
    };
    worker.ready()?;
    let frame = crate::data::project::frame::StageFrame {
        store: store.to_owned(),
        name: project.to_owned(),
        id: copy.to_owned(),
        step: crate::data::project::frame::StageStep::Discard,
    };
    let reply = worker.call("project.stage", frame.encode(), &mut |_| {})?;
    if reply.get_bool("held") && !reply.get_bool("discarded") {
        return Err(refused(
            "Busy",
            format!("project {store}/{project}'s folder copy is held by an active import"),
        ));
    }
    Ok(())
}

/// `store.remove` and `project.delete`: the staged Init copies of `project`
/// (of every project with `None`) go first ([`clean`], [`When::Strict`]).
pub(crate) fn clean_init_staged(home: &Path, store: &str, project: Option<&str>) -> Result<()> {
    let caller = Caller {
        when: When::Strict,
        kinds: Kinds::InitStaged(project),
        ..Caller::before(crate::users::LEASES)
    };
    clean(home, store, caller, None)
}

/// When a cleanup runs, which decides where its failures go (S4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum When {
    /// Before a maintenance call's own work (`store.move`, `store.compact`,
    /// `store.upgrade`, `backup.create`, `backup.restore`): a dead `op`
    /// settles first; that settle, an operation holding the Store and a
    /// stop are the call's answer; an entry that cannot be deleted stays
    /// recorded, its failure goes to `sweep.jsonl`, and the next runs.
    Before,
    /// After a call's commit point: nothing is the call's answer (S2);
    /// every failure goes to `sweep.jsonl`.
    After,
    /// `store.remove` and `project.delete`: no settle; the first failure is
    /// the call's answer.
    Strict,
}

/// Which recorded entries a cleanup deletes.
#[derive(Clone, Copy, Debug)]
pub enum Kinds<'a> {
    /// Every entry.
    All,
    /// Every entry but those of this kind.
    Except(Kind),
    /// The staged Init copies of one project, or of every project.
    InitStaged(Option<&'a str>),
    /// Every entry but a staged backup on this machine: `backup.create`
    /// unstages its own machine's itself, under its own lock.
    NotStagedOn(&'a str),
}

impl Kinds<'_> {
    fn keeps(self, item: &Pending) -> bool {
        match self {
            Self::All => true,
            Self::Except(kind) => item.kind != kind,
            Self::InitStaged(project) => {
                item.kind == Kind::InitStaged
                    && project.is_none_or(|name| item.project.as_deref() == Some(name))
            }
            Self::NotStagedOn(on) => !(item.kind == Kind::BackupStaged && item.on == on),
        }
    }
}

/// Who asks for a cleanup ([`clean`]).
#[derive(Clone, Copy)]
pub struct Caller<'a> {
    /// When it runs.
    pub when: When,
    /// The checks over the Store's users. A delete on another machine
    /// writes a `store.move` `op`, which refuses every new lease until it
    /// ends, so it starts only while nothing else uses the Store; the host
    /// worker's own lease is the one exemption (C2).
    pub related: Related,
    /// The entries it deletes.
    pub kinds: Kinds<'a>,
    /// The caller holds the Store's backup lock (`backup.create`), under
    /// which a staged backup is unstaged; otherwise the cleanup takes it.
    pub creating: bool,
}

impl Caller<'_> {
    /// A maintenance call before its own work: every entry ([`When::Before`]).
    pub fn before(related: Related) -> Self {
        Self {
            when: When::Before,
            related,
            kinds: Kinds::All,
            creating: false,
        }
    }
}

/// The one leftover cleanup (stopfix J2), run only by maintenance calls
/// (a doctor settles and deletes nothing, stopfix J3): settles a dead `op`
/// first ([`When::Before`]), then deletes each entry of the
/// Store's `leftovers` (and legacy `incoming_on` / `last_transfer`) that
/// `caller` names, one attempt each. The stop is read before each delete
/// and never after a delete on another machine is sent (S2); an entry
/// leaves the record only once its bytes are gone (F6); a failure goes to
/// the call or to `sweep.jsonl`, as [`When`] says (S4).
pub fn clean(
    home: &Path,
    store: &str,
    caller: Caller<'_>,
    stop: Option<&AtomicBool>,
) -> Result<()> {
    match (caller.when, run(home, store, caller, stop)) {
        (When::After, Err(refusal)) => {
            let record = paths::store_record(home, store);
            disk::log_swept(home, "store_leftovers", &record, &Err(refusal.message));
            Ok(())
        }
        (_, outcome) => outcome,
    }
}

fn run(home: &Path, store: &str, caller: Caller<'_>, stop: Option<&AtomicBool>) -> Result<()> {
    // Plan from the record returned by recovery. Destructive steps still
    // recheck authority and ownership under their own locks.
    let initial = if caller.when == When::Before {
        let record = settle::touch(home, store, stop)?;
        record.unheld()?;
        record
    } else if let Some(record) = StoreRecord::read(home, store)? {
        record
    } else {
        return Ok(());
    };
    let running = (initial.op())
        .filter(Op::owner_alive)
        .map(|op| op.id().to_owned());
    let items = pending_cleanups(&initial)
        .into_iter()
        .filter(|item| caller.kinds.keeps(item) && (item.by.is_none() || item.by != running));
    for item in items {
        let Err(refusal) = one(home, store, caller, &item, stop) else {
            continue;
        };
        if caller.when == When::Strict || refusal.code == "Stopped" {
            return Err(refusal);
        }
        let label = format!("{} on machine {}", item.kind.as_str(), item.on);
        disk::log_swept(
            home,
            "store_leftovers",
            Path::new(&label),
            &Err(refusal.message),
        );
        if caller.when == When::Before {
            // an operation that took the Store meanwhile is the call's answer
            StoreRecord::of(home, store)?.unheld()?;
        }
    }
    Ok(())
}

/// One entry: the stop is read first, then its bytes go, then the entry.
fn one(
    home: &Path,
    store: &str,
    caller: Caller<'_>,
    item: &Pending,
    stop: Option<&AtomicBool>,
) -> Result<()> {
    if stop.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(stopped(None, false, None));
    }
    match item.kind {
        Kind::BackupStaged => {
            let creating = match caller.creating {
                true => None,
                false => Some(crate::backup::jobs::create::Creating::take(home, store)?),
            };
            unstage_backup(home, store, &item.on, None)?;
            drop(creating);
            forget(home, store, item)
        }
        Kind::RestoreStaging => restore_staging(home, store, item, stop),
        Kind::InitStaged => {
            if let (Some(project), Some(copy)) = (item.project.as_deref(), item.copy.as_deref()) {
                discard_init_staged_copy(home, store, project, &item.on, copy)?;
            }
            forget(home, store, item)
        }
        Kind::StoreCopy | Kind::Partial => copy(home, store, caller.related, item, stop),
        // compaction residue is the engine's own (`push_pending` keeps none)
        Kind::Compaction => Ok(()),
    }
}

/// `item`'s bytes are gone: under the Store's lock its entry leaves the record.
fn forget(home: &Path, store: &str, item: &Pending) -> Result<()> {
    let _store = store::lock(home, store)?;
    let now = StoreRecord::of(home, store)?;
    let after = remove_pending_entry(now.clone(), item);
    if after.to_record() != now.to_record() {
        after.write(home)?;
    }
    Ok(())
}

fn changed(store: &str) -> SdkRefusal {
    refused(
        "Conflict",
        format!("Store {store} changed meanwhile; nothing was deleted"),
    )
}

fn still_pending(record: &StoreRecord, item: &Pending) -> bool {
    pending_cleanups(record).contains(item)
}

/// The ended restores' folders, under the home lock (a restore makes its
/// folder and its lock under it): the sweep walks every `.restore-*` of
/// the home, and the entry goes only when none of this Store's it could
/// take was left: another Store's folder left, or one naming none, does
/// not keep it (`sweep_of`, N3; #373 review F6 and item 6).
fn restore_staging(
    home: &Path,
    store: &str,
    item: &Pending,
    stop: Option<&AtomicBool>,
) -> Result<()> {
    let _home = layerfs_home::lock::home::take_stoppable(home, stop)?;
    let _store = store::lock_stoppable(home, store, stop)?;
    let now = StoreRecord::of(home, store)?;
    now.unheld()?;
    if !still_pending(&now, item) {
        return Err(changed(store));
    }
    let left = crate::backup::jobs::staging::sweep_of(&home.join("store"), store);
    if left > 0 {
        return Err(failed(format!(
            "{left} ended restore folder(s) under {} could not be removed (sweep.jsonl names them); the entry stays",
            home.join("store").display()
        )));
    }
    remove_pending_entry(now, item).write(home)
}

/// A Store copy or partial transfer on a machine the record does not name:
/// under the home lock and the Store's, the Store found idle but for the
/// host worker's own lease (C2) and the stop read a last time, the delete
/// is recorded as a `store.move` `op` at `retire` and sent; nothing after
/// it reads the stop.
fn copy(
    home: &Path,
    store: &str,
    related: Related,
    item: &Pending,
    stop: Option<&AtomicBool>,
) -> Result<()> {
    let current = StoreRecord::of(home, store)?;
    let machine = current.machine()?;
    let original = item.by.as_deref().ok_or_else(|| changed(store))?;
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
    let worker = handoff::observe(home, &current);
    let op = {
        let _home = layerfs_home::lock::home::take_stoppable(home, stop)?;
        let _store = store::lock_stoppable(home, store, stop)?;
        let now = StoreRecord::of(home, store)?;
        now.admit_machine(home)?;
        now.require_settled()?;
        if now.machine()? != machine || !still_pending(&now, item) {
            return Err(changed(store));
        }
        related.check_idle(home, store, Worker::candidate(worker.as_ref(), home, &now)?)?;
        if stop.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err(stopped(None, false, None));
        }
        // Worker readiness may span a move. Only the locked placement
        // can describe the route a subsequent recovery will reconcile.
        let (from, to) = if was_source(&now, item) {
            (&item.on, &machine)
        } else {
            (&machine, &item.on)
        };
        let args = SdkValue::map([("from", SdkValue::text(from)), ("to", SdkValue::text(to))]);
        let op = Op::begin(intent::MOVE, "retire", args)?;
        now.with(op::FIELD, op.to_record().clone()).write(home)?;
        op
    };
    let action = match executor {
        Executor::Local => StoreStep::Retire,
        Executor::Worker(_) => StoreStep::Remove,
    };
    let step_result = if item.kind == Kind::Partial && matches!(executor, Executor::Local) {
        crate::backend::sqlite::step_run::discard_partial(home, store, original)
    } else {
        step(
            home,
            &mut executor,
            &StepFrame::on(store, action).placement(original),
        )
        .map(|_| ())
    };
    if let Err(refusal) = step_result {
        // the end that could not be written goes beside the step's own
        // refusal, its op ended in this process (S4, B3)
        let ended = ended(home, store, &op, "retire", &refusal, false);
        return Err(intent::with_settle(refusal, ended));
    }
    // the copy is gone: a record that cannot say so leaves the op ended in
    // this process and the failure saying the record still names it (B6)
    let written = (|| {
        let _store = store::lock(home, store)?;
        let mut now = StoreRecord::of(home, store)?;
        if now.field(op::FIELD) != Some(op.to_record()) || !still_pending(&now, item) {
            return Err(changed(store));
        }
        now = now.without(op::FIELD);
        now = remove_pending_entry(now, item);
        // A missing partial says nothing about an installed source, or vice versa.
        if item.kind == Kind::Partial && now.text("incoming_on") == Some(item.on.as_str()) {
            now = now.without("incoming_on");
        }
        if item.kind == Kind::StoreCopy && unretired_source(&now) == Some(item.on.as_str()) {
            if let Some(last) = now.field("last_transfer").cloned() {
                let last = with_field(last, "retired", SdkValue::Bool(true));
                now = now.with("last_transfer", last);
            }
        }
        now.write(home)
    })();
    written.map_err(|cause| {
        op.end_in_process();
        intent::unended(store, &op, &cause)
    })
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

/// `backup.create`, under its backup lock: the staged backup on machine
/// `on` is gone, so its entry leaves the record.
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
