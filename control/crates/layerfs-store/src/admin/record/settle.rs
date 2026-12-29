//! Explicit Store maintenance recovery. Each operation decides from its
//! own evidence outside locks. Only a matching record may publish the
//! result. A worker close is checked under the Store lock, never replayed.
use crate::admin::record::intent;
use crate::admin::record::store::{self, StoreRecord};
use crate::backup::jobs::restore_settle::Rebuild;
use layerfs_home::disk;
use layerfs_home::record::intent::Op;
use layerfs_home::record::settle::{self as core, Decision, Reach};
use layerfs_home::reply::outcome::refused;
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

    pub(super) fn parse(text: &str) -> Option<Self> {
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

/// What a decision on a dead Store `op` writes besides `last_op`: the
/// record (its `op` re-phased when the truth names a later phase), the
/// leftovers the operation left, and any project records it completes.
#[doc(hidden)]
pub struct Settled {
    /// Updated Store record to persist.
    pub record: StoreRecord,
    /// Leftover residue entries to record.
    pub left: Vec<Leftover>,
    /// A restore's projects, whose entries the write reads and rebuilds
    /// under the home lock alongside the Store record.
    pub(crate) projects: Option<Rebuild>,
}

impl Settled {
    /// `record` unchanged, nothing left behind.
    pub(crate) fn kept(record: &StoreRecord) -> Self {
        Self {
            record: record.clone(),
            left: Vec::new(),
            projects: None,
        }
    }
}

/// What a Store operation's `decide` answers.
pub(crate) type Decided = Result<Decision<Settled>>;

pub(crate) use super::leftovers::{
    clean_init_staged, discard_init_staged_copy, record_init_staged,
};
pub use super::leftovers::{leftovers, visible, VisibleLeftover};
use super::leftovers::{raw_leftovers, with_raw_leftovers};

pub(crate) fn add_leftover(record: StoreRecord, item: Leftover) -> StoreRecord {
    // Migrate a duplicate partial hint in the same write as the proven
    // move residue. Never turn an uncorroborated hint into copy authority.
    let record = if item.kind == Kind::Partial
        && !item.by.is_empty()
        && record.text("incoming_on") == Some(item.on.as_str())
    {
        record.without("incoming_on")
    } else {
        record
    };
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

pub(crate) fn is_source_copy(item: &SdkValue, from: &str, by: &str) -> bool {
    item.get_text("by") == Some(by)
        && item.get_text("on") == Some(from)
        && item.get_text("kind") == Some(Kind::StoreCopy.as_str())
}

pub(crate) fn remove_leftover(record: StoreRecord, from: &str, by: &str) -> StoreRecord {
    let mut items = raw_leftovers(&record);
    let before = items.len();
    items.retain(|item| !is_source_copy(item, from, by));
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

fn decide(home: &Path, record: &StoreRecord, op: &Op, reach: Reach) -> Decided {
    if op.phase() == intent::WORKER_CLOSE {
        // The exact worker lease must be checked at publication.
        return Ok(Decision::Before(Settled::kept(record)));
    }
    match op.name() {
        name if intent::is_move(name) => crate::backend::sqlite::move_leftover::settle(record, op),
        intent::REMOVE => Ok(Decision::Before(removed(record, op))),
        intent::BACKUP => crate::backup::jobs::ended::settle(record, op),
        intent::RESTORE => crate::backup::jobs::restore_settle::settle(home, record, op),
        intent::COMPACT => crate::admin::maintenance::compact::settle(home, record, op, reach),
        intent::UPGRADE => crate::admin::maintenance::upgrade::settle(home, record, op, reach),
        intent::CREATE => Ok(Decision::Before(Settled::kept(record))),
        _ => Ok(Decision::CannotTell(busy(
            record.name(),
            op,
            "this version does not recognize the operation",
        ))),
    }
}

/// Called only for explicit maintenance. The lease and mount paths never
/// make a decision for an earlier caller. A records-only probe may defer
/// missing evidence, but cannot turn an unknown operation into a failure.
fn recover(
    home: &Path,
    name: &str,
    reach: Reach,
    stop: Option<&AtomicBool>,
) -> Result<Option<StoreRecord>> {
    let Some(read) = StoreRecord::read(home, name)? else {
        return Ok(None);
    };
    if reach == Reach::Calls && read.store_ref().is_ok() {
        read.admit_machine(home)?;
    }
    let op = match read.maintenance_op() {
        Ok(Some(op)) => op,
        Ok(None) => return Ok(Some(read)),
        Err(_) if reach == Reach::Records => return Ok(Some(read)),
        Err(error) => return Err(error),
    };
    let close = op.phase() == intent::WORKER_CLOSE;
    if op.owner_alive() {
        if close && reach == Reach::Calls {
            read.unheld()?;
        }
        return Ok(Some(read));
    }
    let decision = decide(home, &read, &op, reach)?;
    let upgraded = op.name() == intent::UPGRADE && matches!(decision, Decision::After(_));
    let change = match decision {
        Decision::CannotTell(_) if reach == Reach::Records => return Ok(Some(read)),
        Decision::CannotTell(error) | Decision::Live(error) => return Err(error),
        Decision::Before(change) | Decision::After(change) => change,
    };
    let _home = if op.name() == intent::RESTORE {
        Some(layerfs_home::lock::home::take_stoppable(home, stop)?)
    } else {
        None
    };
    let _store = store::lock_stoppable(home, name, stop)?;
    let Some(now) = StoreRecord::read(home, name)? else {
        return Ok(None);
    };
    if now.op().is_none_or(|other| other.id() != op.id()) {
        return Ok(Some(now));
    }
    if read.to_record() != now.to_record() {
        return Err(refused(
            "Conflict",
            format!(
                "the record changed while its ended {} ({}) was being settled; nothing was settled",
                op.name(),
                op.id()
            ),
        ));
    }
    if close {
        now.admit_machine(home)?;
        if let Some(error) = crate::admin::host_worker::handoff::close_released(home, name, &op)? {
            return match reach {
                Reach::Records => Ok(Some(now)),
                Reach::Calls => Err(error),
            };
        }
    }
    if let Some(projects) = change.projects {
        if let Err(error) = projects.refuse_live(home, &op) {
            if reach == Reach::Records && error.code == "Busy" {
                return Ok(Some(now));
            }
            return Err(error);
        }
        projects.write(home)?;
    }
    let mut record = if upgraded {
        change.record.finish_op(op.name())
    } else {
        let ended = change.record.op().filter(|held| held.id() == op.id());
        change
            .record
            .settle_op_as(ended.as_ref().unwrap_or(&op), "stopped", disk::now_ms())
    };
    for item in change.left {
        record = add_leftover(record, item);
    }
    record.write(home)?;
    Op::clear_ended_in_process(op.id());
    Ok(Some(record))
}

/// Legacy removes duplicated machine names in their arguments. Retain an
/// otherwise unrecorded address as a hint. A remove ID cannot identify a
/// previous move's copy or turn a partial into an installed Store.
fn removed(record: &StoreRecord, op: &Op) -> Settled {
    let machine = record.machine().ok();
    let args = op.args();
    if args.get("leftover").is_none() && args.get("leftovers").is_none() {
        return Settled::kept(record);
    }
    let pending = super::leftovers::pending_cleanups(record);
    let listed = match args.get("leftovers") {
        Some(SdkValue::List(items)) => (items.iter())
            .filter_map(|on| match on {
                SdkValue::Text(on) => Some(on.as_str()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    let mut on: Vec<&str> = args
        .get_text("leftover")
        .into_iter()
        .chain(listed)
        .collect();
    on.sort_unstable();
    on.dedup();
    let at = disk::now_ms();
    Settled {
        record: record.clone(),
        left: (on.into_iter())
            .filter(|on| Some(*on) != machine.as_deref())
            .filter(|on| {
                !pending.iter().any(|item| {
                    item.on == *on && matches!(item.kind, Kind::StoreCopy | Kind::Partial)
                })
            })
            .map(|on| Leftover {
                kind: Kind::StoreCopy,
                on: on.to_owned(),
                by: String::new(),
                at,
            })
            .collect(),
        projects: None,
    }
}

/// Explicit recovery of a dead Store `op` from records (and
/// cheap file identity) only; what needs a worker waits for the next write
/// call, since a dead `op` blocks nothing (D2). So does a dead restore
/// whose project entries wait for a live project operation: nothing is
/// written, the `op` stays, and the record as it is now is answered
/// (#373 review F7); a write call's settle ([`touch`]) refuses `Busy`.
pub fn settle_dead(home: &Path, store: &str) -> Result<Option<StoreRecord>> {
    recover(home, store, Reach::Records, None)
}

/// Settles a dead Store `op` before a write or maintenance call runs:
/// answers the record afterwards; an `op` whose owner may still run, or
/// whose truth cannot be read, keeps the Store and refuses (S3).
pub(crate) fn touch(home: &Path, store: &str, stop: Option<&AtomicBool>) -> Result<StoreRecord> {
    match recover(home, store, Reach::Calls, stop)? {
        Some(record) => Ok(record),
        None => StoreRecord::of(home, store),
    }
}

/// The refusal for a dead `op` on Store `store` that may still run.
pub(crate) fn busy(store: &str, op: &Op, why: &str) -> SdkRefusal {
    core::busy("Store", store, op, why)
}
