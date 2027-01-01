//! The worker probe (layerfs-project#227 §2.3; from `machine/doctor.rs`'s
//! worker checks, `machine/worker.rs` and `layerfs_machine`'s
//! `route/guest/diagnostic.rs`): an authenticated hello and one read-only
//! ping, 5 s, sent once and never resent.
//!
//! - `worker.answer` (error): no endpoint and secret are saved, the worker
//!   does not answer, refuses the secret or refuses the ping;
//! - `worker.build` (error): it answers as another build (its protocol or
//!   bundle, or its ping's version), §2.2;
//! - on a stopped machine (its record says so, or, when its worker does
//!   not answer, its provider): `not_checked, blocked_by` the machine with
//!   status `notice`; the worker is not dialled;
//! - `worker.retained` (notice): the host worker keeps write outcomes a
//!   caller may not know (§8.5), read from the home.
//!
//! Neither error carries a fix (D6). On a worker machine `machine start`
//! replaces a worker that does not answer or is of another build and closes
//! the Sandboxes on the machine (`REPLACE`); on the host it leaves a running
//! worker as it is, and one of another build waits for its idle exit
//! (`HOST_REPLACE`).
//!
//! The host machine's worker (`macos-host`, `linux-host`) is probed as
//! `machine get --with live` probes it (`layerfs_machine::status::worker`):
//! its startup and lifetime locks are each tried once, never waited on,
//! and only for a socket with no listener or without its private mode
//! (the rule in `lib.rs`). No worker is started or replaced.
use super::Probe;
use crate::doctor::verdict::{Blocked, Reason, Status, Verdict};
use crate::node::kind::{Id, Kind};
use layerfs_machine::route::{diagnostic_connect, Endpoint};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::time::{Duration, Instant};

/// The answer check.
pub const ANSWER: &str = "worker.answer";
/// The build check.
pub const BUILD: &str = "worker.build";
/// The retained write records check.
pub const RETAINED: &str = "worker.retained";

/// The longest the hello and the ping may take together.
pub const WAIT: Duration = Duration::from_secs(5);

/// Why no call replaces a worker machine's worker: `machine start` replaces
/// it and closes the Sandboxes on the machine (`lifecycle/boot.rs`).
const REPLACE: &str = "no proven remedy (D6): `machine start` replaces a worker that does not answer or is of another build, and closes the Sandboxes on the machine; no proof test covers it here yet";

/// An error of a worker machine's worker, with no remedy ([`REPLACE`]).
fn error(check: &'static str, message: impl Into<String>, evidence: SdkValue) -> Verdict {
    failed(check, message, evidence, REPLACE)
}

/// An error of `check` with no remedy, for `reason`.
fn failed(
    check: &'static str,
    message: impl Into<String>,
    evidence: SdkValue,
    reason: &str,
) -> Verdict {
    (Verdict::found(Status::Error, check, message).evidence(evidence)).no_fix(reason)
}

/// The probe.
pub fn probe(probe: &Probe<'_>) -> Verdict {
    let name = probe.node.id.name.as_str();
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if name == layerfs_home::names::HOST_MACHINE {
        return host::probe(probe);
    }
    guest(probe, name)
}

/// A worker machine's worker: the endpoint its `worker.json` saves. On a
/// stopped machine no worker runs, so it is not dialled: the verdict is
/// `not_checked, blocked_by` the machine (its `machine.provider` notice).
fn guest(probe: &Probe<'_>, name: &str) -> Verdict {
    let recorded = layerfs_machine::record::machine::MachineRecord::read(probe.home, name)
        .ok()
        .flatten()
        .is_some_and(|record| record.recorded_state() == Some("stopped"));
    if recorded {
        return stopped(name);
    }
    let saved = |word: &str| {
        SdkValue::map([
            ("machine", SdkValue::text(name)),
            ("saved", SdkValue::text(word)),
        ])
    };
    let endpoint = match layerfs_home::secret::keys::worker_secret(probe.home, name) {
        Ok(Some(value))
            if !value.secret.is_empty()
                && value.address.ip().is_loopback()
                && value.address.port() != 0 =>
        {
            Endpoint {
                address: value.address,
                secret: value.secret,
            }
        }
        _ if provider_stopped(probe, name) => return stopped(name),
        Ok(_) => {
            let message = "no worker endpoint and secret are saved for it";
            return error(ANSWER, message, saved("absent"));
        }
        Err(_) => {
            let message = "its saved worker endpoint does not read";
            return error(ANSWER, message, saved("unreadable"));
        }
    };
    let wait = probe.limit(WAIT);
    if wait.is_zero() {
        return Verdict::unchecked(Reason::Timeout, Some(ANSWER));
    }
    let worker = match diagnostic_connect(&endpoint, Instant::now() + wait) {
        Ok(worker) => worker,
        Err(_) if probe.expired() => return Verdict::unchecked(Reason::Timeout, Some(ANSWER)),
        Err(refusal) if matches!(refusal.code.as_str(), "Timeout" | "Unavailable") => {
            if provider_stopped(probe, name) {
                return stopped(name);
            }
            let message = format!("its worker does not answer: {}", refusal.message);
            return error(ANSWER, message, code_of(name, &refusal));
        }
        Err(refusal) => {
            let message = format!("its worker refused the saved secret ({})", refusal.code);
            return error(ANSWER, message, code_of(name, &refusal));
        }
    };
    if let Some(expected) = worker.hello.expected() {
        let message = format!(
            "its worker is of another build ({}; this build: {})",
            worker.hello.describe(),
            expected.describe()
        );
        let evidence = SdkValue::map([
            ("machine", SdkValue::text(name)),
            ("worker", worker.hello.to_sdk()),
            ("expected", expected.to_sdk()),
        ]);
        return error(BUILD, message, evidence);
    }
    match worker.ping() {
        Ok(value)
            if value.get_text("kind") == Some("worker")
                && value.get_int("pid").is_some_and(|pid| pid > 0)
                && value.get_text("version") == Some(env!("CARGO_PKG_VERSION")) =>
        {
            Verdict::ok()
        }
        Ok(value) => {
            let said = |key| {
                let text = value.get_text(key);
                SdkValue::opt_text(text.map(|t| t.chars().take(64).collect::<String>()))
            };
            let evidence = SdkValue::map([
                ("machine", SdkValue::text(name)),
                ("kind", said("kind")),
                ("version", said("version")),
                (
                    "expected_version",
                    SdkValue::text(env!("CARGO_PKG_VERSION")),
                ),
            ]);
            let message = "its worker's answer names another process or build";
            error(BUILD, message, evidence)
        }
        Err(_) if probe.expired() => Verdict::unchecked(Reason::Timeout, Some(ANSWER)),
        Err(refusal) if matches!(refusal.code.as_str(), "Timeout" | "Unavailable") => {
            Verdict::unchecked(Reason::Lost, Some(ANSWER))
        }
        Err(refusal) => {
            let message = format!("its worker refused a read-only request ({})", refusal.code);
            error(ANSWER, message, code_of(name, &refusal))
        }
    }
}

/// `not_checked, blocked_by` machine `name`, stopped (a notice): no
/// worker runs on a stopped machine, and nothing that needs it is probed.
fn stopped(name: &str) -> Verdict {
    Verdict::blocked(Blocked {
        by: Id::new(Kind::Machine, name),
        status: Status::Notice,
    })
}

/// Whether machine `name`'s provider says it is stopped, asked once when
/// its worker cannot be reached (within what is left of the budget).
fn provider_stopped(probe: &Probe<'_>, name: &str) -> bool {
    #[cfg(feature = "machine")]
    {
        let seen = super::machine::provider::check(probe, name);
        seen.is_ok_and(|seen| !seen.in_process && !seen.running && seen.notice.is_some())
    }
    #[cfg(not(feature = "machine"))]
    {
        let _ = (probe, name);
        false
    }
}

/// The evidence of a refusal: its code, a word of the worker protocol.
fn code_of(name: &str, refusal: &SdkRefusal) -> SdkValue {
    let code: String = refusal.code.chars().take(64).collect();
    SdkValue::map([
        ("machine", SdkValue::text(name)),
        ("code", SdkValue::text(code)),
    ])
}

/// The host machine's worker.
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod host {
    use super::{failed, Probe, ANSWER, BUILD, RETAINED};
    use crate::doctor::verdict::{Reason, Status, Verdict};
    use layerfs_home::disk::with_field;
    use layerfs_machine::route::{start_failure, HostObservation, LAUNCH_MACHINE_START};
    use layerfs_machine::status::worker::{evidence, observe, TIMEOUT};
    use layerfs_protocol::sdk::SdkValue;
    use std::path::Path;

    /// Why no call replaces the host worker: `machine start` leaves a
    /// running one as it is (`lifecycle/host.rs`), and one of another build
    /// is refused until it exits idle (`route/host/hello.rs`).
    const HOST_REPLACE: &str = "no proven remedy (D6): `machine start` does not replace a running host worker; one of another build is refused until its idle exit; no proof test covers it here yet";

    /// An error of the host worker, with no remedy: `machine start` does
    /// not replace it.
    fn error(check: &'static str, message: impl Into<String>, evidence: SdkValue) -> Verdict {
        failed(check, message, evidence, HOST_REPLACE)
    }

    /// One bounded observation of the host worker, then its retained
    /// write records.
    pub(super) fn probe(probe: &Probe<'_>) -> Verdict {
        use HostObservation::*;
        let home = probe.home;
        let wait = probe.limit(TIMEOUT);
        if wait.is_zero() {
            return Verdict::unchecked(Reason::Timeout, Some(ANSWER));
        }
        let observed = observe(home, wait);
        match &observed {
            // no worker listens: calls run directly, unless its last start
            // failed (#833), which shows here while none listens
            Absent | Stale => {
                if let Some(record) = start_failure(home) {
                    let message = start_failed(home, &record);
                    let evidence = with_field(evidence(&observed), "start_failure", record);
                    return error(ANSWER, message, evidence);
                }
            }
            // a worker holds its lifetime lock (starting, closing or
            // wedged) or a start holds the startup lock
            Owned => return Verdict::unchecked(Reason::Busy, Some(ANSWER)),
            Incompatible(refusal) => {
                return error(BUILD, refusal.message.clone(), evidence(&observed));
            }
            Unreachable(_, _) if probe.expired() => {
                return Verdict::unchecked(Reason::Timeout, Some(ANSWER));
            }
            Unreachable(_, refusal) => {
                return error(ANSWER, refusal.message.clone(), evidence(&observed));
            }
            Ready(_) | Draining(_) => {}
        }
        retained(home)
    }

    /// The message of a recorded failed start, worded by its cause.
    fn start_failed(home: &Path, record: &SdkValue) -> String {
        let message = record.get_text("message").unwrap_or("unknown");
        let host = layerfs_home::names::HOST_MACHINE;
        let stopped = layerfs_machine::record::machine::MachineRecord::read(home, host)
            .ok()
            .flatten()
            .is_some_and(|machine| machine.recorded_state() == Some("stopped"));
        if stopped {
            return format!(
                "host machine {host} is stopped: calls are refused until it starts (the last host worker start failed: {message})"
            );
        }
        match record.get_text("launch") {
            Some(LAUNCH_MACHINE_START) => format!(
                "the last `machine start {host}` failed before its worker published its endpoints: {message} (see log/worker.log)"
            ),
            _ => format!(
                "the last background start of the host worker failed: {message}; calls run directly until a worker starts (see log/worker.log)"
            ),
        }
    }

    /// `worker.retained`: write outcomes the host worker kept because their
    /// caller may not know them. Read from the home: it answers whether
    /// or not a worker runs.
    fn retained(home: &Path) -> Verdict {
        const SHOWN: usize = 5;
        match layerfs_store::admin::host_worker::retained::retained(home, SHOWN) {
            Ok((0, _)) => Verdict::ok(),
            Ok((count, records)) => {
                let dir = layerfs_store::admin::host_worker::retained::retained_dir(home);
                let message = format!(
                    "{count} write outcome(s) a caller may not know are kept in {}; check each record's Branch (`commit list`)",
                    dir.display()
                );
                let evidence = SdkValue::map([
                    ("path", SdkValue::text(dir.display().to_string())),
                    ("count", SdkValue::Int(count as i64)),
                    ("records", SdkValue::List(records)),
                ]);
                Verdict::found(Status::Notice, RETAINED, message).evidence(evidence)
            }
            Err(_) => Verdict::unchecked(Reason::Lost, Some(RETAINED)),
        }
    }
}
