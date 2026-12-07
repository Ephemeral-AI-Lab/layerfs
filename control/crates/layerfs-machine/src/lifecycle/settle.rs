//! Settles dead machine operations (`op`) on `record.json` into `last_op`.
//!
//! Dead `start` and `stop` intents settle from `record.json` alone; dead
//! `create` and `remove` intents probe the provider once outside the home
//! lock within `stop::CHECK` and settle according to whether the provider holds
//! the VM. If the provider cannot answer, the `op` is left intact and the call
//! answers `Unavailable` with a `machine doctor` fix.
use crate::platform as adapters;
use crate::record::machine::{MachineRecord, CREATE, REMOVE, START, STOP};
use layerfs_home::disk;
use layerfs_home::lock::home as lock;
use layerfs_home::record::intent::Op;
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::{refused, shell_word, with_fix};
use layerfs_home::reply::state::Reason;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;
use std::time::Instant;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// What `decide` chooses for a dead `op` before taking the home lock.
pub(crate) struct Settled {
    pub(crate) record: MachineRecord,
}

pub(crate) enum Decision {
    Settled(Settled),
    Unavailable(String),
    Ignore,
}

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

pub(crate) fn decide(
    home: &Path,
    record: &MachineRecord,
    op: &Op,
    progress: Option<(&mut Events<'_>, &str)>,
) -> Result<Decision> {
    match op.name() {
        START | STOP => Ok(Decision::Settled(Settled {
            record: record.clone().with_last_op(op, "stopped", disk::now_ms()),
        })),
        CREATE | REMOVE => {
            if record.removed().is_some() || record.nameless() {
                return Ok(Decision::Settled(Settled {
                    record: record.clone().with_last_op(op, "stopped", disk::now_ms()),
                }));
            }
            let spec = match crate::record::adapter_spec::provider_spec(home, record) {
                Ok(spec) => spec,
                Err(why) => return Ok(Decision::Unavailable(why.message)),
            };
            let deadline = Instant::now() + super::stop::CHECK;
            let status = match progress {
                Some((events, phase)) => {
                    events.run_alive(phase, || adapters::provider_within(&spec, deadline))?
                }
                None => adapters::provider_within(&spec, deadline),
            };
            match status {
                Ok(status) => Ok(Decision::Settled(Settled {
                    record: settle_from_provider(record, op, status.state),
                })),
                Err(why) => Ok(Decision::Unavailable(why.message)),
            }
        }
        _ => Ok(Decision::Ignore),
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

/// Writes `settled` under the home lock if `record.json` still holds the same
/// dead `op` and record state; re-reads and re-decides outside the lock if the
/// record changed meanwhile.
pub(crate) fn apply(
    home: &Path,
    name: &str,
    mut current: MachineRecord,
    mut op: Op,
    mut settled: Settled,
    mut progress: Option<(&mut Events<'_>, &str)>,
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
        let next = progress
            .as_mut()
            .map(|(events, phase)| (&mut **events, *phase));
        settled = match decide(home, &current, &op, next)? {
            Decision::Settled(next) => next,
            Decision::Unavailable(detail) => return Err(provider_unavailable(name, &op, &detail)),
            Decision::Ignore => return Ok(Some(current)),
        };
    }
}

/// Settles a dead intent on machine `name` while emitting heartbeats on `progress`.
pub(crate) fn touch_with(
    home: &Path,
    name: &str,
    mut progress: Option<(&mut Events<'_>, &str)>,
) -> Result<Option<MachineRecord>> {
    let Some(record) = MachineRecord::read(home, name)? else {
        return Ok(None);
    };
    let Some(op) = record.op() else {
        return Ok(Some(record));
    };
    if op.owner_alive() {
        return Ok(Some(record));
    }
    let first = progress
        .as_mut()
        .map(|(events, phase)| (&mut **events, *phase));
    match decide(home, &record, &op, first)? {
        Decision::Settled(settled) => apply(home, name, record, op, settled, progress),
        Decision::Unavailable(detail) => Err(provider_unavailable(name, &op, &detail)),
        Decision::Ignore => Ok(Some(record)),
    }
}

/// If machine `name`'s record exists and holds a dead intent, settles it into
/// `last_op` and returns the updated record. Read calls must never call this.
pub fn touch(home: &Path, name: &str) -> Result<Option<MachineRecord>> {
    touch_with(home, name, None)
}
