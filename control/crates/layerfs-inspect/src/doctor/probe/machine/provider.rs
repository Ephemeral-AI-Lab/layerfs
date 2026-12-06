//! `machine.provider` (from `machine/doctor.rs`, as `layerfs_machine`'s
//! `status::{live, state}` read a machine): its record names a machine
//! this build reaches, no operation on it is unresolved, and its provider
//! answers, within 5 s, with the state of its VM or container. The
//! provider is asked of the VM alone (the worker is the worker probe's),
//! once, and nothing is recorded: unlike a live read, the doctor writes no
//! state it saw.
//!
//! An error: a machine a Store or Sandbox names with no record, a record
//! that cannot be read or names a removed or unknown platform or no VM, an
//! unresolved operation, a provider that is silent (the container engine
//! is down) or holds no VM, or reports it broken. A notice: it is stopped.
//! A running operation is `not_checked, busy`.
// A probe ends with one Verdict, carried here by `Err` and `Judged::Found`;
// its size is the contract's, and boxing it would buy nothing.
#![allow(clippy::result_large_err, clippy::large_enum_variant)]
use crate::doctor::probe::Probe;
use crate::doctor::verdict::{Reason, Status, Verdict};
use layerfs_home::record::intent::{Op, Standing};
use layerfs_machine::platform::{self, Code, HostOs, MachineError, Route, State};
use layerfs_machine::record::machine::{MachineRecord, CREATE, REMOVE};
use layerfs_protocol::sdk::SdkValue;
use std::path::Path;
use std::time::{Duration, Instant};

/// The check code.
pub const PROVIDER: &str = "machine.provider";

/// The longest the provider is waited for.
pub const WAIT: Duration = Duration::from_secs(5);

/// What the provider check leaves for the checks after it.
pub(in crate::doctor::probe) struct Seen {
    /// The machine's record (a built-in machine's first one when it has
    /// none yet).
    pub(in crate::doctor::probe) record: MachineRecord,
    /// Whether its calls run in this process (the host machine): it has no
    /// provider, bundle or data disk of its own.
    pub(in crate::doctor::probe) in_process: bool,
    /// Whether its provider says it runs.
    pub(in crate::doctor::probe) running: bool,
    /// Free bytes of its data disk, when the provider said.
    pub(in crate::doctor::probe) free_disk: Option<u64>,
    /// Its notice (stopped), which a later error or warning outranks.
    pub(in crate::doctor::probe) notice: Option<Verdict>,
}

/// What one answer of a provider says.
#[derive(Clone, Debug, PartialEq)]
pub enum Judged {
    /// The VM or container runs; its data disk's free bytes when said.
    Runs(Option<u64>),
    /// A finding: an error, a stopped notice, or `not_checked` (timeout,
    /// lost).
    Found(Verdict),
}

fn error(message: impl Into<String>, evidence: SdkValue, no_fix: &str) -> Verdict {
    (Verdict::found(Status::Error, PROVIDER, message).evidence(evidence)).no_fix(no_fix)
}

/// The record, platform, operation and provider of machine `name`.
pub(in crate::doctor::probe) fn check(probe: &Probe<'_>, name: &str) -> Result<Seen, Verdict> {
    let home = probe.home;
    let record = record(home, name)?;
    if let Some(op) = record.op() {
        operation(&op)?;
    }
    let platform = match record.platform() {
        Ok(platform) => platform,
        Err(refusal) => {
            let evidence = SdkValue::map([
                ("machine", SdkValue::text(name)),
                (
                    "platform",
                    SdkValue::opt_text(record.platform_name().map(str::to_owned)),
                ),
                ("code", SdkValue::text(&refusal.code)),
            ]);
            let reason = "no proven remedy (D6): `machine remove` of a machine whose platform is gone is not yet proven by a test";
            return Err(error(refusal.message, evidence, reason));
        }
    };
    let mut seen = Seen {
        record,
        in_process: platform.route(HostOs::current()) == Route::InProcess,
        running: false,
        free_disk: None,
        notice: None,
    };
    if seen.in_process {
        // the host machine has no provider: it runs while this computer
        // does, unless it was stopped (its calls are then refused)
        if seen.record.recorded_state() == Some("stopped") {
            let evidence = SdkValue::map([
                ("machine", SdkValue::text(name)),
                ("state", SdkValue::text("stopped")),
            ]);
            let notice = Verdict::found(
                Status::Notice,
                PROVIDER,
                "it is stopped: its calls are refused until it starts",
            );
            seen.notice = Some(notice.evidence(evidence));
        }
        return Ok(seen);
    }
    if seen.record.nameless() {
        let message =
            "its record, from an earlier build, names no VM: this build reaches nothing of it";
        let evidence = SdkValue::map([
            ("machine", SdkValue::text(name)),
            ("vm_name", SdkValue::Null),
        ]);
        let reason = "no proven remedy (D6): `machine remove` (after what is on it) is not yet proven by a test";
        return Err(error(message, evidence, reason));
    }
    let spec = match layerfs_machine::machine_provider_spec(home, &seen.record) {
        Ok(spec) => spec,
        Err(refusal) => {
            let evidence = SdkValue::map([
                ("machine", SdkValue::text(name)),
                ("code", SdkValue::text(&refusal.code)),
            ]);
            let reason = "no remedy: its record makes no valid request to its provider; repair the record by hand";
            return Err(error(refusal.message, evidence, reason));
        }
    };
    let wait = probe.limit(WAIT);
    if wait.is_zero() {
        return Err(Verdict::unchecked(Reason::Timeout, Some(PROVIDER)));
    }
    // the provider is asked of the VM alone: the worker's hello is not ours
    let spec = platform::Spec {
        worker: None,
        ..spec
    };
    let answer = platform::status_within(&spec, Instant::now() + wait);
    match judge(name, &spec.vm_name, answer, probe.expired()) {
        Judged::Runs(free) => {
            seen.running = true;
            seen.free_disk = free;
            Ok(seen)
        }
        Judged::Found(verdict) if verdict.status == Status::Notice => {
            seen.notice = Some(verdict);
            Ok(seen)
        }
        Judged::Found(verdict) => Err(verdict),
    }
}

/// Machine `name`'s record. A built-in machine with none yet is the one
/// its first write makes; any other machine with none is one a Store or
/// Sandbox names (the tree lists it `broken, missing`).
fn record(home: &Path, name: &str) -> Result<MachineRecord, Verdict> {
    let path = layerfs_home::disk::paths::machine_record(home, name);
    match MachineRecord::read(home, name) {
        Ok(Some(record)) => Ok(record),
        Ok(None) if layerfs_home::names::BUILT_IN.contains(&name) => {
            match layerfs_home::disk::opened(home) {
                Ok(file) => Ok(MachineRecord::built_in(name, &file.id)),
                Err(refusal) => {
                    let evidence = SdkValue::map([("code", SdkValue::text(&refusal.code))]);
                    let reason = "no remedy here: the home's own file is home.layout's finding";
                    Err(error(refusal.message, evidence, reason))
                }
            }
        }
        Ok(None) => {
            let message = format!("machine {name} has no record, and a Store or Sandbox names it");
            let evidence = SdkValue::map([
                ("machine", SdkValue::text(name)),
                ("record", SdkValue::text("absent")),
            ]);
            let reason = "no proven remedy (D6): restoring the record needs the machine's platform, and removing what names it is not yet proven";
            Err(error(message, evidence, reason))
        }
        Err(refusal) => {
            let message = format!("its record cannot be read: {}", refusal.message);
            let evidence = SdkValue::map([
                ("machine", SdkValue::text(name)),
                ("code", SdkValue::text(&refusal.code)),
                ("path", SdkValue::text(path.display().to_string())),
            ]);
            let reason = "no remedy: no LayerFS call reads or rewrites a record it cannot read; repair it by hand";
            Err(error(message, evidence, reason))
        }
    }
}

/// The operations a machine's record may hold, and their phases: a
/// record's own words are shown only when they are this build's.
const NAMES: [&str; 4] = [CREATE, REMOVE, "machine.start", "machine.stop"];
const PHASES: [&str; 9] = [
    "create", "delete", "start", "stop", "check", "bundle", "image", "boot", "worker",
];

/// A running operation holds the machine (`busy`); an unresolved one is
/// an error. A certain one a gone owner left holds nothing.
fn operation(op: &Op) -> Result<(), Verdict> {
    let known = NAMES.contains(&op.name());
    let what = match (known, PHASES.contains(&op.phase())) {
        (true, true) => format!("{} (phase {})", op.word(), op.phase()),
        (true, false) => op.word().to_owned(),
        _ => "operation".to_owned(),
    };
    match op.standing() {
        Standing::Running => Err(Verdict::unchecked(Reason::Busy, Some(PROVIDER))),
        Standing::Stale => Ok(()),
        Standing::Unresolved => {
            let shown = |said: &str, words: &[&str]| match words.contains(&said) {
                true => SdkValue::text(said),
                false => SdkValue::Null,
            };
            let evidence = SdkValue::map([
                ("standing", SdkValue::text("unresolved")),
                ("name", shown(op.name(), &NAMES)),
                ("phase", shown(op.phase(), &PHASES)),
            ]);
            let message = format!("the outcome of its {what} is not known");
            let reason = "no proven remedy (D6): a machine write (`machine start`, `machine stop`, or `machine remove`) settles it (read calls leave `op` untouched), and no proof test covers that yet";
            Err(error(message, evidence, reason))
        }
    }
}

/// What the provider's `answer` of machine `machine` (VM or container
/// `vm`) says; `expired` when the probe's budget ran out meanwhile.
pub fn judge(
    machine: &str,
    vm: &str,
    answer: Result<platform::Status, MachineError>,
    expired: bool,
) -> Judged {
    let status = match answer {
        Ok(status) => status,
        Err(failure) if failure.code == Code::Unsupported => {
            let evidence = failed(machine, vm, failure.code);
            let reason = "no remedy: this host cannot run the platform's provider";
            return Judged::Found(error(failure.message, evidence, reason));
        }
        Err(_) if expired => {
            return Judged::Found(Verdict::unchecked(Reason::Timeout, Some(PROVIDER)))
        }
        Err(failure) if failure.code == Code::Unknown => {
            return Judged::Found(Verdict::unchecked(Reason::Lost, Some(PROVIDER)))
        }
        Err(failure) => {
            let evidence = failed(machine, vm, failure.code);
            let reason = "no remedy: no single cause; the provider's own words are the message";
            return Judged::Found(error(failure.message, evidence, reason));
        }
    };
    let evidence = SdkValue::map([
        ("machine", SdkValue::text(machine)),
        ("runtime", SdkValue::text(vm)),
        (
            "state",
            status
                .kernel
                .map_or(SdkValue::Null, |state| SdkValue::text(state.as_str())),
        ),
        (
            "tool_version",
            SdkValue::opt_text(status.tool_version.clone()),
        ),
    ]);
    let found =
        |message: String, reason: &str| Judged::Found(error(message, evidence.clone(), reason));
    match status.kernel {
        None => {
            let why = status.down_reason.clone();
            let why = why.unwrap_or_else(|| "its container engine does not answer".to_owned());
            found(why, "no remedy: starting the container engine is not a LayerFS call")
        }
        Some(State::Missing) => found(
            format!("its provider holds no VM named {vm}"),
            "no proven remedy (D6): `machine remove` (after what is on it) is not yet proven to clear it",
        ),
        Some(State::Failed) => found(
            "its provider reports it broken".to_owned(),
            "no proven remedy (D6): `machine start` is not yet proven to clear it",
        ),
        Some(State::Stopped) => {
            let notice = Verdict::found(Status::Notice, PROVIDER, "its provider answers; it is stopped");
            Judged::Found(notice.evidence(evidence))
        }
        Some(State::Running) => Judged::Runs(status.free_disk),
    }
}

/// The evidence of a provider that failed: its code and the VM asked.
fn failed(machine: &str, vm: &str, code: Code) -> SdkValue {
    SdkValue::map([
        ("machine", SdkValue::text(machine)),
        ("runtime", SdkValue::text(vm)),
        ("code", SdkValue::text(code.as_str())),
    ])
}
