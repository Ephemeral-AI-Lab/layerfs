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
//!
//! Neither error carries a fix (D6): `machine start` replaces a worker that
//! does not answer or is of another build and closes the Sandboxes on the
//! machine (`REPLACE`).
//!
//! Only a worker machine's worker is a node of the doctor's tree: the host
//! machine has none (#900), so its worker, and the write outcomes it keeps
//! (`worker.retained`, still in the check catalog), are not probed here;
//! `machine get --with live` shows the host worker's health.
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

/// The longest the hello and the ping may take together.
pub const WAIT: Duration = Duration::from_secs(5);

/// Why no call replaces a worker machine's worker: `machine start` replaces
/// it and closes the Sandboxes on the machine (`lifecycle/boot.rs`).
const REPLACE: &str = "no proven remedy (D6): `machine start` replaces a worker that does not answer or is of another build, and closes the Sandboxes on the machine; no proof test covers it here yet";

/// An error of a worker machine's worker, with no remedy ([`REPLACE`]).
fn error(check: &'static str, message: impl Into<String>, evidence: SdkValue) -> Verdict {
    (Verdict::found(Status::Error, check, message).evidence(evidence)).no_fix(REPLACE)
}

/// The probe.
pub fn probe(probe: &Probe<'_>) -> Verdict {
    guest(probe, probe.node.id.name.as_str())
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
