//! The Sandbox probe (layerfs-project#227 §2.3, from `sandbox/runtime.rs`
//! and the Sandbox half of `sandbox/doctor.rs`): where its calls run (on
//! this kernel, or behind its saved forward), whether its runtime is the
//! recorded one, 2 s. A Sandbox on a worker machine is probed inside its
//! worker (`remote.rs`), where this probe runs from the worker's own root.
//!
//! - `sandbox.runtime` (error): its records say it has no runtime (stopped,
//!   none recorded, an unresolved operation, the retired docker backend),
//!   its runtime process ended or its pid, start time or boot changed, or
//!   its forward's process did. A runtime with no complete identity, or a
//!   kernel that cannot say, is `not_checked`.
//! - `sandbox.network` (error, Linux): a running namespaces Sandbox's init
//!   stage holds no network of its own, or its host end is missing or
//!   holds another network than its record keeps.
//!
//! The state comes from `layerfs_sandbox::status::state`, so the doctor
//! and `sandbox get` agree. A Sandbox an operation holds is `not_checked`,
//! reason `busy`; one whose machine is not ready is `blocked_by` it. No
//! remedy is proven: removing the Sandbox is not (§2.4).
use super::Probe;
use crate::doctor::verdict::{Blocked, Reason, Status, Verdict};
use crate::node::kind::{Id, Kind};
use layerfs_home::reply::state::{Reason as StateReason, State};
use layerfs_os::process::{self, LocalProcess};
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::record::SandboxRecord;
use std::path::Path;

/// `sandbox.runtime`.
pub const RUNTIME: &str = "sandbox.runtime";
/// `sandbox.network`.
pub const NETWORK: &str = "sandbox.network";

/// Why no remedy is given.
const NO_FIX: &str =
    "no proven remedy: removing the Sandbox (`sandbox remove`) is not proven to clear it";

/// The probe of `sandbox:<name>`.
pub fn probe(probe: &Probe<'_>) -> Verdict {
    judge(probe, false)
}

/// [`probe`] on the worker that runs the Sandbox (`remote::in_worker`),
/// from the worker's root: its machine is that worker, which answers, so
/// it is ready whatever the root's records say of it (they hold no
/// machine records), and its record is the worker's own.
pub fn in_worker(probe: &Probe<'_>) -> Verdict {
    judge(probe, true)
}

/// [`probe`], with the Sandbox's machine taken as ready when `worker`.
fn judge(probe: &Probe<'_>, worker: bool) -> Verdict {
    let (home, name) = (probe.home, probe.node.id.name.as_str());
    let record = match SandboxRecord::read(home, name) {
        Ok(Some(record)) => record,
        Ok(None) => return unchecked(Reason::Lost, "it has no record"),
        Err(_) => return unchecked(Reason::Lost, "its record cannot be read"),
    };
    if let Some(verdict) = recorded(home, &record, worker) {
        return verdict;
    }
    if record.daemon().and_then(|d| d.forward()).is_some() {
        return forward(&record);
    }
    let verdict = local(home, &record);
    if verdict.status != Status::Ok {
        return verdict;
    }
    network(&record)
}

/// `not_checked` for `reason` on `sandbox.runtime`, with `message`.
fn unchecked(reason: Reason, message: &str) -> Verdict {
    Verdict {
        message: Some(message.to_owned()),
        ..Verdict::unchecked(reason, Some(RUNTIME))
    }
}

/// `sandbox.runtime` for `message`, with `evidence`.
fn gone(message: impl Into<String>, evidence: SdkValue) -> Verdict {
    Verdict::found(Status::Error, RUNTIME, message)
        .evidence(evidence)
        .no_fix(NO_FIX)
}

/// What its records alone say of it, when that is its verdict: busy,
/// blocked by its machine, or without a runtime. On its `worker`, its
/// machine is ready.
fn recorded(home: &Path, record: &SandboxRecord, worker: bool) -> Option<Verdict> {
    let state = match worker {
        true => Ok(record.status(&State::Ready)),
        false => layerfs_sandbox::status::state::state(home, record),
    };
    let state = match state {
        Ok(state) => state,
        Err(refusal) => {
            let message = format!("its state cannot be read: {}", refusal.message);
            return Some(unchecked(Reason::Lost, &message));
        }
    };
    let said = || record.message(&state).unwrap_or_default();
    match &state {
        State::Busy { name, phase, .. } => Some(unchecked(
            Reason::Busy,
            &format!("its {name} (phase {phase}) runs"),
        )),
        State::Blocked(by) => Some(Verdict::blocked(Blocked {
            by: Id::new(Kind::Machine, &by.handle),
            status: match by.reason {
                "stopped" | "busy" => Status::NotChecked,
                _ => Status::Error,
            },
        })),
        State::Broken {
            reason: StateReason::Missing,
            ..
        } => {
            let runtime = match record.machine_stopped() {
                true => "stopped",
                false => "none_recorded",
            };
            Some(gone(
                said(),
                SdkValue::map([("runtime", SdkValue::text(runtime))]),
            ))
        }
        State::Broken {
            reason: reason @ (StateReason::Unresolved | StateReason::Unsupported),
            ..
        } => Some(gone(
            said(),
            SdkValue::map([
                ("state", SdkValue::text("broken")),
                ("reason", SdkValue::text(reason.word())),
            ]),
        )),
        // `lost` and `not_answering` a live read recorded: this probe looks
        // again
        _ => None,
    }
}

/// Its process as recorded, when the record names a whole identity.
fn identity(pid: Option<i64>, start: Option<&str>, boot: Option<&str>) -> Option<LocalProcess> {
    let pid = pid.and_then(|p| u32::try_from(p).ok())?;
    let start = start.and_then(|s| s.parse::<u64>().ok())?;
    let boot = (boot.filter(|s| s.len() == 32)).and_then(|s| u128::from_str_radix(s, 16).ok())?;
    Some(LocalProcess {
        pid,
        start,
        boot: Some(boot),
    })
}

/// Which parts of an identity a record names.
fn parts(pid: Option<i64>, start: Option<&str>, boot: Option<&str>) -> SdkValue {
    SdkValue::map([
        ("pid_present", SdkValue::Bool(pid.is_some())),
        ("start_present", SdkValue::Bool(start.is_some())),
        ("boot_present", SdkValue::Bool(boot.is_some())),
    ])
}

/// `sandbox.runtime` of a runtime on this kernel.
fn local(home: &Path, record: &SandboxRecord) -> Verdict {
    let Some(daemon) = record.daemon() else {
        return unchecked(Reason::Lost, "its record names no runtime process");
    };
    // another runtime has no process this check can match
    if !matches!(daemon.runtime(), Some("process" | "namespaces")) {
        return Verdict::ok();
    }
    // a native environment is folders only, with no process of its own
    if daemon.runtime() == Some("process") && daemon.pid().is_none() {
        return Verdict::ok();
    }
    let (pid, start, boot) = (daemon.pid(), daemon.start(), daemon.boot());
    let Some(expected) = identity(pid, start, boot) else {
        return Verdict {
            evidence: parts(pid, start, boot),
            ..unchecked(
                Reason::Lost,
                "its runtime process has no complete identity (pid, start time, boot)",
            )
        };
    };
    match observed(expected) {
        Observation::Present => Verdict::ok(),
        Observation::Unknown => unchecked(
            Reason::Lost,
            "the kernel could not say whether its runtime runs",
        ),
        Observation::Gone => {
            let folder = record.dir(home);
            let workspaces = super::workspace::recorded(&folder).map_or(0, |rows| rows.len());
            let mut message =
                "its runtime process ended, or its pid, start time or boot changed".to_owned();
            if workspaces > 0 {
                message.push_str(&format!(
                    "; removing it loses the uncommitted changes of its {workspaces} recorded \
                     Workspace(s)"
                ));
            }
            gone(
                message,
                SdkValue::map([
                    ("pid", SdkValue::Int(i64::from(expected.pid))),
                    (
                        "runtime",
                        SdkValue::opt_text(daemon.runtime().map(str::to_owned)),
                    ),
                    ("observed", SdkValue::text("ended_or_changed")),
                    (
                        "workspaces_recorded",
                        SdkValue::Int(i64::try_from(workspaces).unwrap_or(i64::MAX)),
                    ),
                ]),
            )
        }
    }
}

/// `sandbox.runtime` of a Sandbox behind its saved forward: the forward
/// names its machine and an address, and its process, when it has one,
/// still runs.
fn forward(record: &SandboxRecord) -> Verdict {
    let Some(daemon) = record.daemon() else {
        return Verdict::ok();
    };
    let Some(forward) = daemon.forward() else {
        return Verdict::ok();
    };
    if forward.machine() != Some(record.machine()) || forward.address().is_none() {
        return gone(
            "its saved forward names no address, or another machine than its own",
            SdkValue::map([
                ("cause", SdkValue::text("forward_incomplete")),
                (
                    "forward_machine",
                    SdkValue::opt_text(forward.machine().map(str::to_owned)),
                ),
                ("sandbox_machine", SdkValue::text(record.machine())),
                (
                    "address_present",
                    SdkValue::Bool(forward.address().is_some()),
                ),
            ]),
        );
    }
    // a shared-port forward has no process of its own
    let Some(pid) = forward.pid() else {
        return Verdict::ok();
    };
    let raw = daemon.to_record();
    let saved = raw.get("forward");
    let start = saved.and_then(|v| v.get_text("pid_start"));
    let boot = saved.and_then(|v| v.get_text("pid_boot"));
    let Some(expected) = identity(Some(pid), start, boot) else {
        return Verdict {
            evidence: parts(Some(pid), start, boot),
            ..unchecked(
                Reason::Lost,
                "its forward's process has no complete identity (pid, start time, boot)",
            )
        };
    };
    match observed(expected) {
        Observation::Present => Verdict::ok(),
        Observation::Unknown => {
            unchecked(Reason::Lost, "its forward's process could not be inspected")
        }
        Observation::Gone => gone(
            "its forward's process ended, or its pid was reused",
            SdkValue::map([
                ("cause", SdkValue::text("forward_process")),
                ("pid", SdkValue::Int(i64::from(expected.pid))),
                ("observed", SdkValue::text("ended_or_reused")),
            ]),
        ),
    }
}

enum Observation {
    Present,
    Gone,
    Unknown,
}

/// Whether `expected` runs on this kernel, the same process by its start
/// time and boot.
fn observed(expected: LocalProcess) -> Observation {
    if expected.pid == 0 || expected.pid > i32::MAX as u32 {
        return Observation::Gone;
    }
    match process::stat(expected.pid) {
        Ok(stat) => match process::boot() {
            Ok(boot)
                if !stat.ended() && stat.start == expected.start && Some(boot) == expected.boot =>
            {
                Observation::Present
            }
            Ok(_) => Observation::Gone,
            Err(_) => Observation::Unknown,
        },
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound || error.raw_os_error() == Some(3) =>
        {
            Observation::Gone
        }
        Err(_) => Observation::Unknown,
    }
}

/// `sandbox.network` of a running namespaces Sandbox on this kernel: its
/// init stage holds a network namespace of its own, and its host end is
/// there with the address its record keeps. Ok for any other.
#[cfg(target_os = "linux")]
fn network(record: &SandboxRecord) -> Verdict {
    use layerfs_sandbox::network::{inspect, pool::link_name, private};
    let Some(daemon) = record.daemon() else {
        return Verdict::ok();
    };
    if daemon.runtime() != Some("namespaces") {
        return Verdict::ok();
    }
    let unknown = |message: String| Verdict {
        message: Some(message),
        ..Verdict::unchecked(Reason::Lost, Some(NETWORK))
    };
    let missing = |message: String| {
        Verdict::found(Status::Error, NETWORK, message)
            .evidence(SdkValue::map([
                ("sandbox", SdkValue::text(record.name())),
                (
                    "network",
                    SdkValue::opt_text(daemon.network().map(str::to_owned)),
                ),
            ]))
            .no_fix(NO_FIX)
    };
    let pid = daemon.pid().and_then(|pid| u32::try_from(pid).ok());
    let (Some(pid), Some(id)) = (pid, daemon.container()) else {
        return unknown("its record names no init process or runtime id".to_owned());
    };
    match private(pid) {
        Ok(true) => {}
        Ok(false) => {
            return missing(
                "its init stage holds no network of its own: an earlier build started it, and \
                 its commands are refused"
                    .to_owned(),
            )
        }
        Err(error) => {
            return unknown(format!(
                "its init stage's network could not be read: {error}"
            ))
        }
    }
    let link = link_name(id);
    let recorded = daemon.network().map(str::to_owned);
    let seen = match inspect() {
        Ok(seen) => seen,
        Err(error) => return unknown(format!("this machine's links could not be read: {error}")),
    };
    let Some((_, addresses)) = seen.links.iter().find(|(name, _)| *name == link) else {
        return missing(format!("its host end {link} is missing"));
    };
    // the record keeps the guest's address; the host end holds the other
    // address of the same /31
    let matches = (recorded.as_deref())
        .and_then(|line| line.split_once(' '))
        .is_some_and(|(name, guest)| {
            let guest = layerfs_sandbox::network::pool::Ipv4Net::parse(guest);
            name == link
                && guest
                    .is_some_and(|guest| addresses.iter().any(|host| host.base() == guest.base()))
        });
    match matches {
        true => Verdict::ok(),
        false => missing(format!(
            "its host end {link} does not hold the network its record keeps ({})",
            recorded.as_deref().unwrap_or("none")
        )),
    }
}

/// No Sandbox network to check off Linux.
#[cfg(not(target_os = "linux"))]
fn network(_record: &SandboxRecord) -> Verdict {
    Verdict::ok()
}
