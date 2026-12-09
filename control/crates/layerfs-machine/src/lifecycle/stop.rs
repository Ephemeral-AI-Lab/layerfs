//! `machine.stop` (#535 P1): closes every Sandbox on the machine, then
//! stops the worker and, where there is one, the VM; its disks and Stores
//! stay (one root, one build, 2026-12-09: never refused because Sandboxes
//! or Workspaces are there). Built-in `native` answers at once. A call that
//! had nothing to do answers `unchanged: true` and records nothing (call
//! surface 2.0); one that works records its `op` and reports its phases.
use super::boot::start_lock;
use super::progress::Phases;
use super::start::{done, with_closed};
use crate::platform::{self as adapters, Code, Platform};
use crate::record::adapter_spec::{self as record, machine_of, refusal};
use crate::record::machine::{MachineRecord, STOP};
use crate::{Closed, Reach, Related};
use layerfs_home::disk::paths;
use layerfs_home::lock::home;
use layerfs_home::names::MachineName;
use layerfs_home::record::intent::Op;
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::{failed, shell_word, with_fix, Outcome};
use layerfs_home::reply::state::State;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, SdkRefusal>;

/// How long a stop waits for the provider to say whether a machine its
/// record calls stopped is.
pub(super) const CHECK: Duration = Duration::from_secs(10);

/// The phases of a stop.
pub const STOP_PHASES: [&str; 2] = ["check", "stop"];

/// Whether machine `record` describes is stopped already: its record says
/// so, no worker is recorded for it, and its provider agrees. A provider
/// that cannot be asked answers no: the stop then runs and says why.
fn stopped(home: &Path, machine: &MachineRecord, events: &mut Events<'_>) -> Result<bool> {
    let name = machine.name();
    if machine.recorded(0) != State::Stopped || paths::worker_record(home, name).exists() {
        return Ok(false);
    }
    let Ok(spec) = record::provider_spec(home, machine) else {
        return Ok(false);
    };
    let seen = events.run_alive("check", || {
        adapters::provider_within(&spec, Instant::now() + CHECK)
    })?;
    Ok(matches!(
        seen,
        Ok(adapters::Status {
            state: adapters::State::Stopped | adapters::State::Missing,
            ..
        })
    ))
}

/// `machine.stop(machine)`: under its `start.lock`, so no `machine.start`
/// runs meanwhile, every Sandbox on it is closed (through its worker when
/// that answers and is this build's, [`Reach::Worker`]), then its worker
/// and VM stop and `worker.json` goes; the Sandboxes its worker did not
/// close then go by their records ([`Reach::Ended`]). Answers `closed`.
/// Its disks and Stores stay. A machine that is stopped already answers
/// `unchanged: true`, or, when Sandboxes are still recorded on it, closes
/// them by their records. A lost reply keeps the `op`, uncertain
/// (unowned), and the next machine write settles it into `last_op`
/// (`machine get <m> --with live` preserves `op`).
pub fn stop(home: &Path, name: &MachineName, related: Related, events: &mut Events<'_>) -> Outcome {
    let home = home.to_path_buf();
    super::settle::touch_with(&home, name.as_str(), Some((events, "check")))?;
    let machine = machine_of(&home, name)?;
    if machine.platform()? == Platform::Host {
        return Ok(done(name, None));
    }
    if stopped(&home, &machine, events)? {
        if (related.sandboxes_on)(&home, name)?.is_empty() {
            return Ok(done(name, None));
        }
        // its provider says it is stopped: what is recorded on it ended
        let _start = start_lock(&home, name)?;
        let closed = (related.close_on)(&home, name, Reach::Ended, events)?;
        let done = with_closed(done(name, Some("stopped")), &closed);
        return Ok(with_stopped(done, false, &[]));
    }
    let mut phases = Phases::new(events, &STOP_PHASES);
    let _start = start_lock(&home, name)?;
    super::settle::touch_with(&home, name.as_str(), Some((phases.events(), "check")))?;
    phases.begin("check");
    // a worker that answers and is this build's closes each Sandbox
    // itself, before the stop records its `op` (a Sandbox call is refused
    // while a machine call holds the machine)
    let mut closed = match super::boot::this_builds(&home, name)? {
        true => (related.close_on)(&home, name, Reach::Worker, phases.events())?,
        false => Closed::default(),
    };
    let (spec, mut op) = {
        let _lock = home::take(&home)?;
        let machine = machine_of(&home, name)?;
        let spec = record::spec(&home, &machine)
            .map_err(|r| related.nameless_fix(&home, name.as_str(), r))?;
        let op = Op::begin(STOP, "check", SdkValue::Null)?;
        machine.with_op(&op).write(&home)?;
        (spec, op)
    };
    if let Err(stopped) = phases.checkpoint("check", name.as_str()) {
        let _lock = home::take(&home)?;
        record::update(&home, name, |record| {
            record.with_last_op(&op, "stopped", layerfs_home::disk::now_ms())
        })?;
        return Err(stopped);
    }
    op = super::boot::enter(&home, name.as_str(), op, "stop", &mut phases)?;
    let stopped = phases.run_alive("stop", || adapters::stop(&spec));
    let lock = home::take(&home)?;
    match stopped {
        Ok(Ok(())) => {
            match std::fs::remove_file(paths::worker_record(&home, name)) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(failed(error)),
            }
            record::update(&home, name, |record| {
                let record = record.with("state", SdkValue::text("stopped"));
                record.mended().without_op()
            })?;
            drop(lock);
            // what its worker did not close ended with it
            let ended = (related.close_on)(&home, name, Reach::Ended, phases.events())?;
            closed.closed.extend(ended.closed);
            closed.closed.sort();
            closed.left.extend(ended.left);
            phases.end();
            let done = with_closed(done(name, Some("stopped")), &closed);
            Ok(with_stopped(done, false, &[]))
        }
        // a lost reply: whether it stopped is not known
        Ok(Err(error)) if error.code == Code::Unknown => {
            let op = op.as_uncertain().unowned();
            record::update(&home, name, |record| {
                (record.with_op(&op)).with("error", SdkValue::text(&error.message))
            })?;
            op.log_uncertain(&home, "machine", name, &error.message);
            Err(with_fix(
                refusal(error),
                format!("layerfs machine stop {}", shell_word(name.as_str())),
            ))
        }
        // refused: the machine is as it was
        Ok(Err(error)) => {
            record::update(&home, name, MachineRecord::without_op)?;
            Err(refusal(error))
        }
        Err(refusal) => {
            record::update(&home, name, MachineRecord::without_op)?;
            Err(refusal)
        }
    }
}

/// A stop's answer with `forced`, and for a forced stop `unknown_workspaces`
/// (the Workspaces whose uncommitted changes are then not known) with its
/// count when it was cut. What it closed is [`with_closed`]'s.
pub fn with_stopped(answer: SdkValue, forced: bool, workspaces: &[String]) -> SdkValue {
    // the list keeps its first 20, its count only when it was cut
    let shown = layerfs_home::reply::values::shown(
        workspaces.iter().map(SdkValue::text).collect(),
        0,
        false,
    );
    let mut answer = answer;
    if forced {
        for (key, value) in [
            ("unknown_workspaces", shown.0),
            ("unknown_workspaces_count", shown.1),
        ] {
            answer = layerfs_home::disk::with_field(answer, key, value);
        }
    }
    layerfs_home::disk::with_field(answer, "forced", SdkValue::Bool(forced))
}
