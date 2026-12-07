//! Settles dead machine operations (`op`) on `record.json` into `last_op`,
//! through the settle core (`layerfs_home::record::settle`).
//!
//! Dead `start` and `stop` intents settle from `record.json` alone; dead
//! `create` and `remove` intents probe the provider once outside the home
//! lock within `stop::CHECK` and settle according to whether the provider holds
//! the VM. If the provider cannot answer, the `op` is left intact and the call
//! answers `Unavailable` with a `machine doctor` fix. The decision is made
//! once and written once under the home lock, only if the record did not
//! change meanwhile; otherwise the call is refused `Conflict` (no re-decide).
use crate::platform as adapters;
use crate::record::machine::{MachineRecord, CREATE, REMOVE, START, STOP};
use layerfs_home::disk;
use layerfs_home::lock::entity::EntityLock;
use layerfs_home::record::intent::Op;
use layerfs_home::record::settle::{self as core, Decision, Hold, Reach};
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::{refused, shell_word, with_fix};
use layerfs_home::reply::state::Reason;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::cell::RefCell;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

type Result<T> = std::result::Result<T, SdkRefusal>;

fn settle_from_provider(record: &MachineRecord, op: &Op, state: adapters::State) -> MachineRecord {
    let now = disk::now_ms();
    let phase = op.phase();
    match (op.name(), state == adapters::State::Missing) {
        (CREATE, true) => record
            .clone()
            .broken_as(
                Reason::Missing,
                &format!("its create stopped in {phase} before its VM was made"),
            )
            .with_last_op(op, "stopped", now),
        (CREATE, false) => record
            .clone()
            .with("state", SdkValue::text("failed"))
            .broken_as(
                Reason::Failed,
                &format!("its create stopped in {phase} after its VM was made"),
            )
            .with_last_op(op, "stopped", now),
        (REMOVE, true) => record
            .clone()
            .broken_as(
                Reason::Missing,
                &format!("its remove stopped in {phase} after its VM was removed"),
            )
            .with_last_op(op, "stopped", now),
        (REMOVE, false) => {
            let base = if record.reason().is_none() {
                record.clone().without("error")
            } else {
                record.clone()
            };
            base.with_last_op(op, "stopped", now)
        }
        _ => record.clone().with_last_op(op, "stopped", now),
    }
}

fn provider_unavailable(name: &str, op: &Op, detail: &str) -> SdkRefusal {
    let message = format!(
        "machine {name}'s {} stopped in {} and its provider could not say whether it finished: {detail}",
        op.word(),
        op.phase()
    );
    with_fix(
        refused("Unavailable", message),
        format!("layerfs machine doctor {}", shell_word(name)),
    )
}

/// Machine `name` as the settle core's entity: its record is under the
/// home's lock, and heartbeats go to `progress` while the provider is asked.
struct Machine<'a, 'e> {
    home: &'a Path,
    name: &'a str,
    progress: RefCell<Option<(&'a mut Events<'e>, &'a str)>>,
}

impl core::Entity for Machine<'_, '_> {
    type Record = MachineRecord;
    /// The settled record, made from the record decided on.
    type Change = MachineRecord;

    fn home(&self) -> &Path {
        self.home
    }

    fn read(&self) -> Result<Option<MachineRecord>> {
        MachineRecord::read(self.home, self.name)
    }

    /// Only the operations this build settles: another's is left as it is.
    fn op(&self, record: &MachineRecord) -> Option<Op> {
        record
            .op()
            .filter(|op| matches!(op.name(), START | STOP | CREATE | REMOVE))
    }

    fn same(&self, decided: &MachineRecord, now: &MachineRecord) -> bool {
        decided.to_record() == now.to_record()
    }

    fn hold(&self, _op: &Op) -> Hold {
        Hold::Home
    }

    fn lock(&self, _stop: Option<&AtomicBool>) -> Result<EntityLock> {
        Err(refused(
            "Failed",
            "a machine record is held by the home's lock only",
        ))
    }

    fn decide(
        &self,
        record: &MachineRecord,
        op: &Op,
        reach: Reach,
    ) -> Result<Decision<MachineRecord>> {
        let stopped = || record.clone().with_last_op(op, "stopped", disk::now_ms());
        if matches!(op.name(), START | STOP) || record.removed().is_some() || record.nameless() {
            return Ok(Decision::Before(stopped()));
        }
        let cannot =
            |detail: &str| Decision::CannotTell(provider_unavailable(self.name, op, detail));
        if reach == Reach::Records {
            return Ok(cannot("the provider is not asked on this path"));
        }
        let spec = match crate::record::adapter_spec::provider_spec(self.home, record) {
            Ok(spec) => spec,
            Err(why) => return Ok(cannot(&why.message)),
        };
        let deadline = Instant::now() + super::stop::CHECK;
        let status = match self.progress.borrow_mut().as_mut() {
            Some((events, phase)) => {
                events.run_alive(*phase, || adapters::provider_within(&spec, deadline))?
            }
            None => adapters::provider_within(&spec, deadline),
        };
        Ok(match status {
            Ok(status) => Decision::Before(settle_from_provider(record, op, status.state)),
            Err(why) => cannot(&why.message),
        })
    }

    fn apply(
        &self,
        _now: MachineRecord,
        _op: &Op,
        settled: MachineRecord,
    ) -> Result<MachineRecord> {
        settled.write(self.home)?;
        Ok(settled)
    }
}

/// Settles a dead intent on machine `name` while emitting heartbeats on `progress`.
pub(crate) fn touch_with<'a, 'e>(
    home: &'a Path,
    name: &'a str,
    progress: Option<(&'a mut Events<'e>, &'a str)>,
) -> Result<Option<MachineRecord>> {
    let machine = Machine {
        home,
        name,
        progress: RefCell::new(progress),
    };
    core::settle(&machine, Reach::Calls, None)
}

/// If machine `name`'s record exists and holds a dead intent, settles it into
/// `last_op` and returns the updated record. Read calls must never call this.
pub fn touch(home: &Path, name: &str) -> Result<Option<MachineRecord>> {
    touch_with(home, name, None)
}
