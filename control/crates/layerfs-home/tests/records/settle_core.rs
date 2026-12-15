//! The settle core (`record::settle`) on a record held in memory: one
//! decision, one write under the lock, and every refusal it answers.
use layerfs_home::lock::entity::{self, EntityLock};
use layerfs_home::record::intent::Op;
use layerfs_home::record::settle::{settle, Decision, Entity, Hold, Reach};
use layerfs_home::reply::outcome::refused;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// A record held in memory, its lock a file in a scratch folder; what
/// `decide` answers and how often it ran are the test's.
struct Toy {
    dir: PathBuf,
    record: RefCell<SdkValue>,
    decision: RefCell<Option<Decision<&'static str>>>,
    decided: Cell<usize>,
    /// Written by "another process" between the decision and the lock.
    meanwhile: RefCell<Option<SdkValue>>,
    fail_write: bool,
}

impl Toy {
    fn new(tag: &str, op: SdkValue, decision: Decision<&'static str>) -> Self {
        let dir =
            std::env::temp_dir().join(format!("layerfs-settle-core-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self {
            dir,
            record: RefCell::new(SdkValue::map([("op", op), ("n", SdkValue::Int(0))])),
            decision: RefCell::new(Some(decision)),
            decided: Cell::new(0),
            meanwhile: RefCell::new(None),
            fail_write: false,
        }
    }
}

impl Entity for Toy {
    type Record = SdkValue;
    type Change = &'static str;
    fn home(&self) -> &Path {
        &self.dir
    }
    fn read(&self) -> Result<Option<SdkValue>> {
        Ok(Some(self.record.borrow().clone()))
    }
    fn op(&self, record: &SdkValue) -> Option<Op> {
        Op::of(record)
    }
    fn same(&self, decided: &SdkValue, now: &SdkValue) -> bool {
        decided == now
    }
    fn hold(&self, _op: &Op) -> Hold {
        Hold::Entity
    }
    fn lock(&self, stop: Option<&AtomicBool>) -> Result<EntityLock> {
        entity::take_stoppable(&self.dir.join("lock"), entity::WAIT, "held", stop)
    }
    fn decide(&self, _: &SdkValue, _: &Op, _: Reach) -> Result<Decision<&'static str>> {
        self.decided.set(self.decided.get() + 1);
        if let Some(changed) = self.meanwhile.borrow_mut().take() {
            *self.record.borrow_mut() = changed;
        }
        Ok(self.decision.borrow_mut().take().expect("decided once"))
    }
    fn apply(&self, now: SdkValue, op: &Op, change: &'static str) -> Result<SdkValue> {
        if self.fail_write {
            return Err(refused("Failed", "the disk is full"));
        }
        let written = layerfs_home::disk::with_field(now, "op", SdkValue::Null);
        let written = layerfs_home::disk::with_field(written, "last_op", op.last_op("stopped", 1));
        let written = layerfs_home::disk::with_field(written, "change", SdkValue::text(change));
        *self.record.borrow_mut() = written.clone();
        Ok(written)
    }
}

fn dead_op() -> SdkValue {
    SdkValue::map([
        ("id", SdkValue::text("op-1")),
        ("name", SdkValue::text("store.compact")),
        ("phase", SdkValue::text("build")),
        ("owner", SdkValue::map([("pid", SdkValue::Int(0))])),
    ])
}

fn refusal(code: &str) -> SdkRefusal {
    refused(code, code)
}

#[test]
fn a_decision_is_written_once_under_the_lock() {
    let toy = Toy::new("written", dead_op(), Decision::After("installed"));
    let written = settle(&toy, Reach::Calls, None).unwrap().unwrap();
    assert_eq!(written.get("op"), Some(&SdkValue::Null));
    assert_eq!(written.get_text("change"), Some("installed"));
    assert_eq!(
        written.get("last_op").and_then(|l| l.get_text("phase")),
        Some("build")
    );
    assert_eq!(toy.decided.get(), 1);
}

#[test]
fn live_and_cannot_tell_keep_the_op_and_refuse() {
    for decision in [
        Decision::Live(refusal("Busy")),
        Decision::CannotTell(refusal("Unavailable")),
    ] {
        let toy = Toy::new("kept", dead_op(), decision);
        let before = toy.record.borrow().clone();
        let err = settle(&toy, Reach::Calls, None).unwrap_err();
        assert!(
            matches!(err.code.as_str(), "Busy" | "Unavailable"),
            "{err:?}"
        );
        assert_eq!(*toy.record.borrow(), before, "the op was touched");
    }
}

#[test]
fn a_lease_keeps_what_it_cannot_tell_and_goes_on() {
    let toy = Toy::new("lease", dead_op(), Decision::CannotTell(refusal("Busy")));
    let kept = settle(&toy, Reach::Records, None).unwrap().unwrap();
    assert_eq!(kept.get("op"), Some(&dead_op()));
    // a live owner is not even decided: the lease path refuses it elsewhere
    assert_eq!(toy.decided.get(), 1);
}

#[test]
fn a_record_changed_meanwhile_is_refused_conflict_without_a_second_decision() {
    let toy = Toy::new("changed", dead_op(), Decision::Before("left"));
    let changed = SdkValue::map([("op", dead_op()), ("n", SdkValue::Int(1))]);
    *toy.meanwhile.borrow_mut() = Some(changed.clone());
    let err = settle(&toy, Reach::Calls, None).unwrap_err();
    assert_eq!(err.code, "Conflict", "{err:?}");
    assert_eq!(toy.decided.get(), 1, "decided again");
    assert_eq!(
        *toy.record.borrow(),
        changed,
        "the other writer's change was lost"
    );
}

#[test]
fn an_op_settled_meanwhile_answers_the_current_record() {
    let toy = Toy::new("settled", dead_op(), Decision::Before("left"));
    let other = SdkValue::map([("op", SdkValue::Null), ("n", SdkValue::Int(2))]);
    *toy.meanwhile.borrow_mut() = Some(other.clone());
    assert_eq!(settle(&toy, Reach::Calls, None).unwrap(), Some(other));
}

#[test]
fn a_failed_write_reaches_the_caller() {
    let mut toy = Toy::new("failed", dead_op(), Decision::After("x"));
    toy.fail_write = true;
    let err = settle(&toy, Reach::Calls, None).unwrap_err();
    assert_eq!(err.code, "Failed");
    assert_eq!(toy.record.borrow().get("op"), Some(&dead_op()));
}

#[test]
fn no_op_and_a_live_owner_are_not_decided() {
    let toy = Toy::new("none", SdkValue::Null, Decision::After("x"));
    settle(&toy, Reach::Calls, None).unwrap();
    let mine = Op::begin("store.compact", "build", SdkValue::Null).unwrap();
    let live = Toy::new("live", mine.to_record().clone(), Decision::After("x"));
    settle(&live, Reach::Calls, None).unwrap();
    assert_eq!(toy.decided.get() + live.decided.get(), 0);
}
