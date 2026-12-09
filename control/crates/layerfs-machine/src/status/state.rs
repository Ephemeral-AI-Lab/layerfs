//! A machine's state from its record alone (call surface 2.0): one of the
//! six state words with its companion, derived with no probe, so
//! `machine list`, `machine get`, the home's tree, a Store's or Sandbox's
//! `blocked_by` and the machine doctor all say the same thing of it.
//!
//! The record holds what a lifecycle call or a live read last found: the
//! `op` of a create, start, stop or remove in flight; `state` (`running`
//! or `stopped`); and,
//! while the machine is broken, `reason` (a [`Reason`] word) with the
//! sentence behind it in `error`. In order: a live owner's `op` is `busy`;
//! a gone owner's unsettled `create` `op` is `broken` `failed`; any other gone
//! owner's `op` (`remove`, `start`, `stop` or certain `op`) is ignored (a
//! read writes nothing); a platform removed in
//! 2.0 is `broken` `unsupported`; a machine whose platform has no provider
//! (`native`) is always `ready`; a record
//! with no `vm_name` (an earlier build's) is `broken` `outdated` with the
//! fix `machine remove`, after the removes of what is recorded on it
//! ([`MachineRecord::status_held`]); a recorded `reason` is `broken` with it,
//! except an `outdated` that another build recorded; then
//! `running` is `ready` and anything else `stopped`. `unknown` is never
//! recorded: only a live read that could not be made answers it.
//!
//! `outdated` says the worker is not the one the recording build expects,
//! so the record keeps that worker beside it (`outdated_by`, `{ protocol,
//! bundle, error }`, [`crate::route::Hello::this_build`]). A read by a
//! build that expects another worker (or of a record with no
//! `outdated_by`, made before it was kept) does not answer it: it answers
//! the recorded `state`, as for any other records-only read, and dials
//! nothing. Its next live read or start finds and records its own verdict.
//! This build records `outdated` in `outdated_by` alone, never in
//! `reason`: a build older than `outdated_by` reads a `reason` as its own
//! verdict, so a newer build's `outdated` showed every Sandbox blocked
//! there and offered a forced stop (2026-12-09). A `reason: outdated` an
//! earlier build wrote beside `outdated_by` is read as before.
//!
//! Built without the `machine` feature too: the caller says whether the
//! record's platform was removed (`layerfs-sandbox`'s
//! `status::inventory::machine_state` asks the platform policy).
use crate::record::machine::{Holders, MachineRecord, CREATE, REMOVE};
use layerfs_home::record::intent::{Op, Standing};
use layerfs_home::reply::outcome::{refused, shell_word, with_fix, with_next};
use layerfs_home::reply::state::{Reason, State};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};

/// The record field that holds a broken machine's reason code.
pub const REASON: &str = "reason";

/// The record field that names, beside an `outdated` reason, the worker the
/// build that recorded it expects (`{ protocol, bundle }`).
pub const OUTDATED_BY: &str = "outdated_by";

/// The reason codes a machine's record may hold.
const RECORDED: [Reason; 6] = [
    Reason::EngineDown,
    Reason::NotAnswering,
    Reason::Outdated,
    Reason::Missing,
    Reason::Failed,
    Reason::Unsupported,
];

/// The reason `word` names, when a machine's record may hold it.
pub fn reason_of(word: &str) -> Option<Reason> {
    RECORDED.into_iter().find(|reason| reason.word() == word)
}

/// The host's own command that starts Docker: the `fix` of `engine_down`.
pub fn start_docker() -> &'static str {
    match cfg!(target_os = "macos") {
        true => "open -a Docker",
        false => "sudo systemctl start docker",
    }
}

/// The `fix` of a worker that runs and does not answer (`not_answering`):
/// a stop and a start, the stop forced when Sandboxes are recorded on the
/// machine (nothing can be sent through that worker to remove them).
pub fn replace_worker(machine: &str, sandboxes: usize) -> String {
    let force = if sandboxes > 0 { " --force" } else { "" };
    format!(
        "layerfs machine stop {machine}{force} && layerfs machine start {machine}",
        machine = shell_word(machine)
    )
}

/// The `fix` of a worker of another build (`outdated`; ruling R2 replaced
/// 2026-12-09): a start, which replaces it with this build's and starts the
/// Sandboxes recorded on the machine again on the new one, their records,
/// images, private roots and homes kept (`lifecycle::upgrade`). It refuses
/// `Busy`, naming each, while a Workspace is mounted in one of them.
pub fn upgrade_worker(machine: &str) -> String {
    format!(
        "layerfs machine start {machine}",
        machine = shell_word(machine)
    )
}

/// The call that settles a dead `op`: `machine remove` for a `remove`,
/// `machine start` for `create`, `start` or `stop`.
pub fn settle(machine: &str, op: &Op) -> String {
    match op.name() {
        REMOVE => format!(
            "layerfs machine remove {machine}",
            machine = shell_word(machine)
        ),
        _ => format!(
            "layerfs machine start {machine}",
            machine = shell_word(machine)
        ),
    }
}

/// The one runnable line that fixes a machine broken for `reason`, when
/// there is one.
fn fix(machine: &str, reason: Reason, removed: bool, sandboxes: usize) -> Option<String> {
    match reason {
        Reason::EngineDown => Some(start_docker().to_owned()),
        // a start replaces a worker of another build, keeping its Sandboxes
        Reason::Outdated => Some(upgrade_worker(machine)),
        // a start does not replace a worker that runs and does not answer
        Reason::NotAnswering => Some(replace_worker(machine, sandboxes)),
        Reason::Failed => Some(format!(
            "layerfs machine start {machine}",
            machine = shell_word(machine)
        )),
        Reason::Missing => Some(format!(
            "layerfs machine remove {machine}",
            machine = shell_word(machine)
        )),
        Reason::Unsupported if removed => Some(format!(
            "layerfs machine remove {machine}",
            machine = shell_word(machine)
        )),
        _ => None,
    }
}

/// How many Sandboxes are on it, as a sentence's end.
pub(crate) fn count(sandboxes: usize) -> String {
    match sandboxes {
        1 => "1 Sandbox is on it".to_owned(),
        n => format!("{n} Sandboxes are on it"),
    }
}

impl MachineRecord {
    /// The reason code the record holds, while the machine is broken.
    pub fn reason(&self) -> Option<Reason> {
        self.text(REASON).and_then(reason_of)
    }

    /// The record as broken for `reason`, with the sentence behind it.
    /// `outdated` goes into [`OUTDATED_BY`] alone, the worker this build
    /// expects with the sentence (`error`), and clears `reason`: a build
    /// that predates `outdated_by` never reads it (see the module).
    pub fn broken_as(self, reason: Reason, message: &str) -> Self {
        if reason == Reason::Outdated {
            let by = crate::route::Hello::this_build().to_sdk();
            let by = layerfs_home::disk::with_field(by, "error", SdkValue::text(message));
            return (self.without(REASON).with("error", SdkValue::Null)).with(OUTDATED_BY, by);
        }
        let record = self.without(OUTDATED_BY);
        let record = record.with(REASON, SdkValue::text(reason.word()));
        record.with("error", SdkValue::text(message))
    }

    /// Whether the record's `outdated` is this build's verdict: the worker
    /// kept beside it ([`OUTDATED_BY`]) is the one this build expects. One
    /// another build recorded (or a record with none) says nothing of this
    /// build's worker.
    pub fn outdated_here(&self) -> bool {
        self.field(OUTDATED_BY)
            .is_some_and(|by| crate::route::Hello::of(by) == crate::route::Hello::this_build())
    }

    /// The reason the record holds that this build answers: `outdated`
    /// when [`OUTDATED_BY`] is this build's verdict, with or without a
    /// `reason` beside it; an `outdated` another build recorded is none
    /// ([`Self::outdated_here`]).
    pub fn current_reason(&self) -> Option<Reason> {
        match self.reason() {
            Some(Reason::Outdated) | None => self.outdated_here().then_some(Reason::Outdated),
            reason => reason,
        }
    }

    /// The sentence behind this build's `outdated` verdict: the one kept in
    /// [`OUTDATED_BY`], else (an earlier build's record) its `error`.
    pub fn outdated_error(&self) -> Option<&str> {
        (self.field(OUTDATED_BY))
            .and_then(|by| by.get_text("error"))
            .or_else(|| self.text("error"))
    }

    /// Whether nothing on the machine can be reached again: its record has
    /// no 2.0 name (an earlier build's), or a live read found that its
    /// provider holds no VM of its name (`missing`, area 10). A Store or
    /// Sandbox recorded on it then goes by its records alone, and its fix
    /// removes those first, then the machine.
    pub fn gone(&self) -> bool {
        self.nameless() || (self.provided() && self.reason() == Some(Reason::Missing))
    }

    /// Refuses a call that needs the VM of a machine a live read found
    /// `missing`: `Failed`, its remove as the fix, which the call boundary
    /// widens to the chain of what is on it (as for a record with no
    /// `vm_name`). A live read still probes it, and mends it if the VM is back.
    pub fn vm_present(&self) -> Result<(), SdkRefusal> {
        if self.nameless() || !self.gone() {
            return Ok(());
        }
        let said = self
            .text("error")
            .unwrap_or("its provider holds no VM of its name");
        let message = format!(
            "machine {}'s VM is gone ({said}); only its records remain",
            self.name()
        );
        let fix = crate::record::machine::no_vm_name_fix(self.name(), Holders::default());
        Err(with_fix(
            layerfs_home::reply::outcome::refused("Failed", message),
            fix,
        ))
    }

    /// The record with no reason and no `error`: the machine is not broken.
    pub fn mended(self) -> Self {
        self.without(REASON)
            .without(OUTDATED_BY)
            .with("error", SdkValue::Null)
    }

    /// The machine's state as its record says it, with no probe. `removed`
    /// says its platform was removed in 2.0; `sandboxes` is how many
    /// Sandboxes are recorded on it, which the `fix` of an outdated worker
    /// depends on. See the module's doc for the order.
    pub fn status(&self, removed: bool, sandboxes: usize) -> State {
        let name = self.name();
        if let Some(op) = self.op() {
            if op.standing() == Standing::Running {
                return State::Busy {
                    name: op.word().to_owned(),
                    phase: op.phase().to_owned(),
                    started_ms: op.started_ms(),
                };
            }
            if !op.owner_alive() && op.name() == CREATE {
                let fix = fix(name, Reason::Failed, false, sandboxes);
                return State::broken(Reason::Failed, fix.as_deref());
            }
        }
        if removed {
            let fix = fix(name, Reason::Unsupported, true, sandboxes);
            return State::broken(Reason::Unsupported, fix.as_deref());
        }
        if name == layerfs_home::names::HOST_MACHINE && self.recorded_state() == Some("stopped") {
            return State::Stopped;
        }
        if !self.provided() {
            return State::Ready;
        }
        // a record an earlier build made, with no provider name: only its
        // record can go
        if self.nameless() {
            let fix = crate::record::machine::no_vm_name_fix(name, Holders::default());
            return State::broken(Reason::Outdated, Some(&fix));
        }
        if let Some(reason) = self.current_reason() {
            let fix = fix(name, reason, false, sandboxes);
            return State::broken(reason, fix.as_deref());
        }
        match self.recorded_state() {
            Some("running") => State::Ready,
            _ => State::Stopped,
        }
    }

    /// [`Self::status`] with what is recorded on the machine named
    /// (`held`): a record with no `vm_name`, or one whose VM a live read
    /// found `missing` ([`Self::gone`]), that still holds Sandboxes, Stores
    /// or old Firecracker records shows the line its remove's `InUse`
    /// refusal carries ([`super::record::no_vm_name_fix`]), not a bare
    /// remove that is refused.
    pub fn status_held(&self, removed: bool, held: Holders<'_>) -> State {
        match self.status(removed, held.sandboxes.len()) {
            State::Broken {
                reason: reason @ (Reason::Outdated | Reason::Missing),
                ..
            } if self.gone() => {
                let fix = crate::record::machine::no_vm_name_fix(self.name(), held);
                State::broken(reason, Some(&fix))
            }
            state => state,
        }
    }

    /// The sentence behind a broken machine's reason, the long form's
    /// `message`: the record's `error`; for an outdated worker with
    /// Sandboxes on the machine it names how many; for an unsettled dead
    /// create it says which phase stopped and what settles it.
    pub fn message(&self, state: &State, sandboxes: usize) -> Option<String> {
        let State::Broken { reason, .. } = state else {
            return None;
        };
        if self.nameless() {
            return Some(crate::record::machine::no_vm_name(self.name()));
        }
        let said = self.text("error").map(str::to_owned);
        match reason {
            Reason::Outdated => {
                let said = self
                    .outdated_error()
                    .unwrap_or("its worker is from another build");
                Some(match sandboxes {
                    0 => said.to_owned(),
                    n => format!(
                        "{said}; {}, which `layerfs machine start {}` keeps",
                        count(n),
                        shell_word(self.name())
                    ),
                })
            }
            Reason::Failed => {
                if let Some(op) = self
                    .op()
                    .filter(|op| !op.owner_alive() && op.name() == CREATE)
                {
                    let fix = settle(self.name(), &op);
                    let stopped = match op.phase() {
                        phase @ ("bundle" | "boot" | "worker") => format!("stopped in {phase}"),
                        _ => "stopped before finishing".to_owned(),
                    };
                    return Some(format!("its create {stopped}; {fix} settles it"));
                }
                said
            }
            _ => said,
        }
    }

    /// Refuses a new operation on the machine while `op` holds it: `Busy`
    /// while its owner lives, `Unavailable` while an unsettled dead `create`
    /// or `remove` remains on the record, naming `op` for the caller's next
    /// step.
    pub(crate) fn held_by(&self, op: &Op) -> Result<(), SdkRefusal> {
        let name = self.name();
        if !op.owner_alive() && matches!(op.name(), CREATE | REMOVE) {
            let fix = settle(name, op);
            let stopped = match op.phase() {
                phase @ ("bundle" | "boot" | "worker" | "check" | "delete") => {
                    format!("stopped in {phase}")
                }
                _ => "stopped before finishing".to_owned(),
            };
            let message = format!(
                "machine {name}: its {} {stopped}; the next machine call settles it",
                op.word()
            );
            return Err(with_next(
                with_fix(refused("Unavailable", message), fix),
                "op",
                op.shown(),
            ));
        }
        let Err(refusal) = op.blocks("machine", name, "machine get", "machine remove") else {
            return Ok(());
        };
        Err(with_next(refusal, "op", op.shown()))
    }
}

/// The state of machine `name` when it has no record: a built-in machine
/// exists with or without one, ready when its platform (which has its
/// name) has no provider (`native`), else never started (`docker`); any
/// other machine a Store or Sandbox still names is `broken` `missing`.
pub fn unrecorded(name: &str) -> State {
    match layerfs_home::names::BUILT_IN.contains(&name) {
        true if layerfs_home::names::built_in_platform(name) == Some("host") => State::Ready,
        true => State::Stopped,
        false => State::broken(Reason::Missing, None),
    }
}

/// The state of machine `name` whose record is there but cannot be read:
/// `broken` `failed`, its doctor (which names the record, `machine.record`)
/// as the fix. A list shows it as one item; a Store or Sandbox on it is
/// blocked by it; nothing else fails for it (RF re-check N-D).
pub fn unreadable(name: &str) -> State {
    State::broken(Reason::Failed, Some(&unreadable_fix(name)))
}

/// The fix of machine `name` whose record cannot be read.
pub fn unreadable_fix(name: &str) -> String {
    format!("layerfs machine doctor {name}", name = shell_word(name))
}
