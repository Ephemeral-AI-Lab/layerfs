//! Settle for Store operations. A dead Store `op` settles through the one
//! settle core ([`layerfs_home::record::settle`]): this module is the
//! Store's `Entity` (its record, its lock, the decision of each operation
//! from record, compaction status or local file truth) and the leftovers a
//! decision records; [`super::leftovers::clean`] deletes them.
use crate::admin::record::intent;
use crate::admin::record::store::{self, StoreRecord};
use crate::backup::jobs::restore_settle::Rebuild;
use layerfs_home::disk;
use layerfs_home::record::intent::Op;
use layerfs_home::record::settle::{self as core, Decision, Hold, Reach};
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

/// Store `name` of `home`, as the settle core ([`layerfs_home::record::settle`]) sees it.
struct Store<'a> {
    home: &'a Path,
    name: &'a str,
    /// `decide` found a dead upgrade's run done (B4): `apply` ends its `op`
    /// as the run's success would, never as `stopped`.
    done: std::cell::Cell<bool>,
    /// `apply` refused because a dead restore's project entries wait for a
    /// live project operation ([`Rebuild::refuse_live`], B5): a lease or
    /// mount then goes on ([`settle_dead`], #373 review F7).
    waits: std::cell::Cell<bool>,
}

impl<'a> Store<'a> {
    fn new(home: &'a Path, name: &'a str) -> Self {
        Store {
            home,
            name,
            done: std::cell::Cell::new(false),
            waits: std::cell::Cell::new(false),
        }
    }
}

impl core::Entity for Store<'_> {
    type Record = StoreRecord;
    type Change = Settled;

    fn home(&self) -> &Path {
        self.home
    }

    fn read(&self) -> Result<Option<StoreRecord>> {
        StoreRecord::read(self.home, self.name)
    }

    fn op(&self, record: &StoreRecord) -> Option<Op> {
        record.op()
    }

    fn same(&self, decided: &StoreRecord, now: &StoreRecord) -> bool {
        decided.to_record() == now.to_record()
    }

    /// A restore's settlement may write its project records, which the home
    /// lock guards: the home lock, then the Store's.
    fn hold(&self, op: &Op) -> Hold {
        match op.name() {
            intent::RESTORE => Hold::HomeThenEntity,
            _ => Hold::Entity,
        }
    }

    fn lock(&self, stop: Option<&AtomicBool>) -> Result<layerfs_home::lock::entity::EntityLock> {
        store::lock_stoppable(self.home, self.name, stop)
    }

    fn decide(&self, record: &StoreRecord, op: &Op, reach: Reach) -> Decided {
        if op.phase() == intent::WORKER_CLOSE {
            return Ok(
                match crate::admin::host_worker::handoff::worker_released(self.home, self.name, op)?
                {
                    true => Decision::Before(Settled::kept(record)),
                    false => Decision::CannotTell(refused(
                        "InUse",
                        format!("Store {} has a pending host worker close fence", self.name),
                    )),
                },
            );
        }
        match op.name() {
            name if intent::is_move(name) => {
                crate::backend::sqlite::move_leftover::settle(record, op)
            }
            intent::REMOVE => Ok(Decision::Before(removed(record, op))),
            intent::BACKUP => crate::backup::jobs::ended::settle(record, op),
            intent::RESTORE => crate::backup::jobs::restore_settle::settle(self.home, record, op),
            intent::COMPACT => {
                crate::admin::maintenance::compact::settle(self.home, record, op, reach)
            }
            intent::UPGRADE => {
                let decided =
                    crate::admin::maintenance::upgrade::settle(self.home, record, op, reach)?;
                self.done.set(matches!(decided, Decision::After(_)));
                Ok(decided)
            }
            intent::CREATE => Ok(Decision::Before(Settled::kept(record))),
            _ => Ok(Decision::CannotTell(busy(
                self.name,
                op,
                "this version does not recognize the operation",
            ))),
        }
    }

    fn apply(&self, _now: StoreRecord, op: &Op, settled: Settled) -> Result<StoreRecord> {
        if let Some(projects) = settled.projects {
            let live = projects.refuse_live(self.home, op);
            // only a live operation in the way is a wait; a listing that
            // fails stays a failure on every path
            self.waits
                .set(matches!(&live, Err(refusal) if refusal.code == "Busy"));
            live?;
            projects.write(self.home)?;
        }
        let ended = (settled.record.op())
            .filter(|held| held.id() == op.id())
            .unwrap_or_else(|| op.clone());
        let mut record = match self.done.get() {
            true => settled.record.finish_op(ended.name()),
            false => (settled.record).settle_op_as(&ended, "stopped", disk::now_ms()),
        };
        for item in settled.left {
            record = add_leftover(record, item);
        }
        record.write(self.home)?;
        Ok(record)
    }
}

/// A dead `store.remove` (A3): every copy its `op.args` names besides the
/// record's own machine (`leftover`, and `leftovers` when there were
/// several) may still be there, so each becomes a `store_copy` leftover the
/// next remove deletes before it removes the record.
fn removed(record: &StoreRecord, op: &Op) -> Settled {
    let machine = record.machine().ok();
    let args = op.args();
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
            .map(|on| Leftover {
                kind: Kind::StoreCopy,
                on: on.to_owned(),
                by: op.id().to_owned(),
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
    let entity = Store::new(home, store);
    match core::settle(&entity, Reach::Records, None) {
        Err(_) if entity.waits.get() => StoreRecord::read(home, store),
        settled => settled,
    }
}

/// Settles a dead Store `op` before a write or maintenance call runs:
/// answers the record afterwards; an `op` whose owner may still run, or
/// whose truth cannot be read, keeps the Store and refuses (S3).
pub(crate) fn touch(home: &Path, store: &str, stop: Option<&AtomicBool>) -> Result<StoreRecord> {
    match core::settle(&Store::new(home, store), Reach::Calls, stop)? {
        Some(record) => Ok(record),
        None => StoreRecord::of(home, store),
    }
}

/// The refusal for a dead `op` on Store `store` that may still run.
pub(crate) fn busy(store: &str, op: &Op, why: &str) -> SdkRefusal {
    core::busy("Store", store, op, why)
}
