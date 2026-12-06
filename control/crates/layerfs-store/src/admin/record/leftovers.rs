//! Store `leftovers` residue inspection (`visible`, `leftovers`) and worker
//! `init_staged` residue recording and lazy cleanup (#225 Step 7).
use crate::admin::record::intent;
use crate::admin::record::settle::{
    pending_cleanups, remove_pending_entry, Kind, Leftover, Pending,
};
use crate::admin::record::store::{self, StoreRecord, LEFTOVERS};
use crate::admin::route::executor::{self, Executor};
use layerfs_home::record::intent::{Op, Standing};
use layerfs_home::reply::outcome::refused;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;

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
            project: entry.project,
            copy: entry.copy,
            bytes: entry.bytes,
        });
    }
    if let Some(op) = op.as_ref().filter(|op| {
        !op.owner_alive() && op.phase() != intent::WORKER_CLOSE && intent::is_move(op.name())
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
                        project: None,
                        copy: None,
                        bytes: None,
                    });
                }
            }
        }
    }
    if standing != Some(Standing::Running) {
        if let Some(on) = record.text("incoming_on") {
            let kind = Kind::Partial.as_str();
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
                            project: None,
                            copy: None,
                            bytes: None,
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

pub(super) fn raw_leftovers(record: &StoreRecord) -> Vec<SdkValue> {
    match record.field(LEFTOVERS) {
        Some(SdkValue::List(items)) => items.clone(),
        _ => Vec::new(),
    }
}

pub(super) fn with_raw_leftovers(record: StoreRecord, items: Vec<SdkValue>) -> StoreRecord {
    if items.is_empty() {
        record.without(LEFTOVERS)
    } else {
        record.with(LEFTOVERS, SdkValue::List(items))
    }
}

/// Records an interrupted worker `project.init` staging copy (`incoming/init-<copy>`)
/// on Store `store`'s `leftovers` list under locks so `project.delete`, `store.compact`,
/// `store.move`, and `doctor` keep visibility and clean it lazily.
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

/// Discards recorded `init_staged` leftovers on `store` (optionally scoped to
/// one `project`), removing each cleared entry from `StoreRecord.leftovers`.
/// Returns how many matching `init_staged` entries were cleaned.
pub(crate) fn clean_init_staged(home: &Path, store: &str, project: Option<&str>) -> Result<usize> {
    clean_init_staged_inner(home, store, project, false)
}

/// Best-effort variant of [`clean_init_staged`] for maintenance callers:
/// leaves entries on unreachable workers in `leftovers` instead of failing the call.
pub(crate) fn clean_init_staged_best_effort(home: &Path, store: &str) -> Result<usize> {
    clean_init_staged_inner(home, store, None, true)
}

fn clean_init_staged_inner(
    home: &Path,
    store: &str,
    project: Option<&str>,
    best_effort: bool,
) -> Result<usize> {
    let Some(initial) = StoreRecord::read(home, store)? else {
        return Ok(0);
    };
    let running_id = initial
        .op()
        .filter(|op| op.standing() == Standing::Running)
        .map(|op| op.id().to_owned());
    let items: Vec<Pending> = pending_cleanups(&initial)
        .into_iter()
        .filter(|item| {
            item.kind == Kind::InitStaged
                && item.by.as_deref() != running_id.as_deref()
                && project.is_none_or(|name| item.project.as_deref() == Some(name))
        })
        .collect();
    if items.is_empty() {
        return Ok(0);
    }
    let mut cleaned = 0usize;
    for item in &items {
        if let (Some(name), Some(copy)) = (item.project.as_deref(), item.copy.as_deref()) {
            if let Err(err) = discard_init_staged_copy(home, store, name, &item.on, copy) {
                if !best_effort || err.code == "Stopped" {
                    return Err(err);
                }
                if let Some(now) = StoreRecord::read(home, store)? {
                    now.unheld()?;
                }
                continue;
            }
        }
        let _home = layerfs_home::lock::home::take(home)?;
        let _store = store::lock(home, store)?;
        if let Some(now) = StoreRecord::read(home, store)? {
            remove_pending_entry(now, item).write(home)?;
        }
        cleaned += 1;
    }
    Ok(cleaned)
}
