//! Settles dead machine operations (`op`) on `record.json` into `last_op`.
//!
//! Only dead `start` and `stop` intents are settled here: `machine.start`
//! and `machine.stop` converge idempotently from the machine's current state,
//! so settling those does not probe the provider. Dead `create` and `remove`
//! intents are left for PR2.
use crate::record::machine::{MachineRecord, START, STOP};
use layerfs_home::disk;
use layerfs_home::lock::home as lock;
use layerfs_home::record::intent::Op;
use layerfs_protocol::sdk::SdkRefusal;
use std::path::Path;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// What `decide` chooses for a dead `op` before taking the home lock.
pub(crate) struct Settled {
    pub(crate) record: MachineRecord,
}

/// Decides how a dead `op` on `record` settles, without holding the home lock.
pub(crate) fn decide(record: &MachineRecord, op: &Op) -> Result<Option<Settled>> {
    match op.name() {
        START | STOP => Ok(Some(Settled {
            record: record.clone().with_last_op(op, "stopped", disk::now_ms()),
        })),
        _ => Ok(None),
    }
}

/// Writes `settled` under the home lock if `record.json` still holds the same
/// dead `op` and record state; re-reads and re-decides outside the lock if the
/// record changed meanwhile.
pub(crate) fn apply(
    home: &Path,
    name: &str,
    mut current: MachineRecord,
    mut op: Op,
    mut settled: Settled,
) -> Result<Option<MachineRecord>> {
    loop {
        {
            let _home = lock::take(home)?;
            let Some(now) = MachineRecord::read(home, name)? else {
                return Ok(None);
            };
            let Some(now_op) = now.op() else {
                return Ok(Some(now));
            };
            if now_op.owner_alive() {
                return Ok(Some(now));
            }
            if now_op.id() == op.id() && now.to_record() == current.to_record() {
                settled.record.write(home)?;
                return Ok(Some(settled.record));
            }
            current = now;
            op = now_op;
        }
        let Some(next) = decide(&current, &op)? else {
            return Ok(Some(current));
        };
        settled = next;
    }
}

/// If machine `name`'s record exists and holds a dead `start`/`stop` intent,
/// settles it into `last_op` and returns the updated record. Read calls must
/// never call this.
pub fn touch(home: &Path, name: &str) -> Result<Option<MachineRecord>> {
    let Some(record) = MachineRecord::read(home, name)? else {
        return Ok(None);
    };
    let Some(op) = record.op() else {
        return Ok(Some(record));
    };
    if op.owner_alive() {
        return Ok(Some(record));
    }
    let Some(settled) = decide(&record, &op)? else {
        return Ok(Some(record));
    };
    apply(home, name, record, op, settled)
}
