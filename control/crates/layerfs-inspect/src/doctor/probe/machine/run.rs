//! Runs the machine node's checks in probe order.
use super::super::Probe;
#[cfg(feature = "machine")]
use super::{disk, install, macos_route, provider, share};
use crate::doctor::verdict::Verdict;

/// The data disk check.
pub const DISK: &str = "machine.disk";

/// The probe.
#[cfg(not(feature = "machine"))]
pub fn probe(_probe: &Probe<'_>) -> Verdict {
    use crate::doctor::verdict::Status;
    let message = "this build has no machine adapters: no request can be made to a provider";
    let verdict = Verdict::found(Status::Error, "machine.provider", message);
    verdict.no_fix("no remedy: a build with the machine adapters is needed")
}

/// The probe.
#[cfg(feature = "machine")]
pub fn probe(probe: &Probe<'_>) -> Verdict {
    let name = probe.node.id.name.as_str();
    let seen = match provider::check(probe, name) {
        Ok(seen) => seen,
        Err(verdict) => return verdict,
    };
    let later = if seen.in_process {
        match name == layerfs_home::names::HOST_MACHINE {
            true => install::host_daemon(probe.options.build)
                .or_else(share::check)
                .or_else(macos_route::check),
            false => None,
        }
    } else {
        install::bundle().or_else(|| match seen.running {
            true => data_disk(probe, name, seen.free_disk),
            false => None,
        })
    };
    later.or(seen.notice).unwrap_or_else(Verdict::ok)
}

/// `machine.disk` of running worker machine `name`: the provider's free
/// bytes, else its worker's (one ping); a disk neither measured is no
/// finding here (the worker probe reports a worker that does not answer).
#[cfg(feature = "machine")]
fn data_disk(probe: &Probe<'_>, name: &str, free: Option<u64>) -> Option<Verdict> {
    use layerfs_protocol::sdk::SdkValue;
    let free = free.or_else(|| pinged(probe, name))?;
    let evidence = vec![("machine", SdkValue::text(name))];
    disk::room(DISK, "its data disk", free, evidence)
}

/// The free bytes machine `name`'s worker answers one read-only ping with,
/// within what is left of the probe's budget.
#[cfg(feature = "machine")]
fn pinged(probe: &Probe<'_>, name: &str) -> Option<u64> {
    use layerfs_machine::route::{diagnostic_connect, Endpoint};
    let saved = layerfs_home::secret::keys::worker_secret(probe.home, name).ok()??;
    let endpoint = Endpoint {
        address: saved.address,
        secret: saved.secret,
    };
    let wait = probe.limit(provider::WAIT);
    if wait.is_zero() {
        return None;
    }
    let worker = diagnostic_connect(&endpoint, std::time::Instant::now() + wait).ok()?;
    let answer = worker.ping().ok()?;
    u64::try_from(answer.get_int("free_disk")?).ok()
}
