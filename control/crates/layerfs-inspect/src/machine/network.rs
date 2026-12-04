//! The machine's read-only Sandbox network section and worker read.
#[cfg(target_os = "linux")]
use layerfs_home::reply::outcome::refused;
use layerfs_home::reply::outcome::Outcome;
#[cfg(any(target_os = "linux", feature = "machine"))]
use layerfs_protocol::sdk::SdkValue;
#[cfg(any(target_os = "linux", feature = "machine"))]
use layerfs_sandbox::record::SandboxRecord;
use std::path::Path;

/// The worker operation that answers [`report`].
pub const OP: &str = "network.inspect";
/// The worker's answer to [`OP`]: [`report`] of its own root.
pub fn inspect_in_worker(root: &Path) -> Outcome {
    report(root)
}

/// The host ends of the Sandboxes `records` keep, with each one's name:
/// the link its runtime id names and the one its recorded network names,
/// whichever machine it is on.
#[cfg(any(target_os = "linux", feature = "machine"))]
pub(super) fn owned_links(records: &[SandboxRecord]) -> Vec<(String, String)> {
    use layerfs_sandbox::network::pool::link_name;
    let mut owned = Vec::new();
    for record in records {
        let daemon = record.daemon();
        let named = (daemon.and_then(|d| d.container()).map(link_name))
            .into_iter()
            .chain(
                [record.network(), daemon.and_then(|d| d.network())]
                    .into_iter()
                    .flatten()
                    .filter_map(|line| line.split_whitespace().next().map(str::to_owned)),
            );
        for link in named {
            if !owned.iter().any(|(seen, _)| *seen == link) {
                owned.push((link, record.name().to_owned()));
            }
        }
    }
    owned
}

/// [`owned_links`] of every Sandbox recorded in `home`, on any machine. A
/// record that cannot be read refuses it, naming why: no link is then told
/// a leftover (its delete fix would cut a live Sandbox's network).
#[cfg(any(target_os = "linux", feature = "machine"))]
pub(super) fn owned_in(home: &Path) -> Result<Vec<(String, String)>, String> {
    match layerfs_sandbox::record::sandboxes(home) {
        Ok(records) => Ok(owned_links(&records)),
        Err(refusal) => Err(format!(
            "this home's Sandbox records could not be read, so no Sandbox link can be told a \
             leftover: {}",
            refusal.message
        )),
    }
}

/// This kernel's Sandbox network as doctor reads it: `{ table, forwarding,
/// links: [{ link, addresses, sandbox }] }`, where `sandbox` names the
/// Sandbox recorded under `root`, on any machine, whose host end the link
/// is, or is null.
#[cfg(target_os = "linux")]
pub(crate) fn report(root: &Path) -> Outcome {
    use layerfs_sandbox::network::inspect;
    let seen = inspect().map_err(|error| {
        refused(
            "Failed",
            format!("this machine's Sandbox network could not be read: {error}"),
        )
    })?;
    let owners = owned_in(root).map_err(|why| refused("Failed", why))?;
    let links = (seen.links.iter())
        .map(|(link, addresses)| {
            let owner = owners.iter().find(|(name, _)| name == link);
            SdkValue::map([
                ("link", SdkValue::text(link)),
                (
                    "addresses",
                    SdkValue::List(
                        addresses
                            .iter()
                            .map(|a| SdkValue::text(a.to_string()))
                            .collect(),
                    ),
                ),
                ("sandbox", SdkValue::opt_text(owner.map(|(_, s)| s.clone()))),
            ])
        })
        .collect();
    Ok(SdkValue::map([
        ("table", SdkValue::Bool(seen.table)),
        (
            "forwarding",
            seen.forwarding.map_or(SdkValue::Null, SdkValue::Bool),
        ),
        ("links", SdkValue::List(links)),
    ]))
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn report(_root: &Path) -> Outcome {
    Err(layerfs_home::reply::outcome::refused(
        "Unsupported",
        "Sandbox networks are Linux only",
    ))
}

/// The links of a [`report`].
#[cfg(feature = "machine")]
fn links(report: &SdkValue) -> &[SdkValue] {
    match report.get("links") {
        Some(SdkValue::List(links)) => links.as_slice(),
        _ => &[],
    }
}

/// The links of a [`report`] no Sandbox of the home owns: the report names
/// no owner, and `owned` ([`owned_links`] of every Sandbox the home
/// records, on any machine) does not hold it.
#[cfg(feature = "machine")]
fn leftovers<'a>(report: &'a SdkValue, owned: &[(String, String)]) -> Vec<&'a str> {
    (links(report).iter())
        .filter(|link| matches!(link.get("sandbox"), None | Some(SdkValue::Null)))
        .filter_map(|link| link.get_text("link"))
        .filter(|link| !owned.iter().any(|(name, _)| name == link))
        .collect()
}

/// `machine get --with live`'s `network` section (layerfs-project#227 §5;
/// it left the doctor): machine `name`'s Sandbox network as the side that
/// runs its Sandboxes reads it, `{ table, forwarding, links: [{ link,
/// addresses, sandbox }], leftovers }`. `sandbox` names the Sandbox of the
/// home whose host end the link is, on any machine; `leftovers` the links
/// no Sandbox of the home owns (on a Linux host they may be another home's),
/// null when the home's Sandbox records cannot all be read, since then no
/// link can be told a leftover. Read by its worker (the worker operation
/// `network.inspect`, one connection within 5 s), or by this process for a
/// machine whose calls run here on Linux, as root; null where it does not
/// apply or was not read (another OS, not root, a worker that did not
/// answer). Report-only: nothing is removed.
#[cfg(feature = "machine")]
pub fn section(home: &Path, name: &str) -> SdkValue {
    let Ok(report) = read(home, name) else {
        return SdkValue::Null;
    };
    let owned = owned_in(home).ok();
    let shown = (links(&report).iter())
        .map(|link| {
            let named = link.get_text("sandbox").or_else(|| {
                let link = link.get_text("link")?;
                let owners = owned.as_deref().unwrap_or_default();
                (owners.iter())
                    .find(|(held, _)| held == link)
                    .map(|(_, sandbox)| sandbox.as_str())
            });
            layerfs_home::disk::with_field(link.clone(), "sandbox", SdkValue::opt_text(named))
        })
        .collect();
    let leftovers = owned.as_deref().map_or(SdkValue::Null, |owned| {
        SdkValue::List(
            (leftovers(&report, owned).into_iter())
                .map(SdkValue::text)
                .collect(),
        )
    });
    SdkValue::map([
        ("table", report.get("table").cloned().unwrap_or_default()),
        (
            "forwarding",
            report.get("forwarding").cloned().unwrap_or_default(),
        ),
        ("links", SdkValue::List(shown)),
        ("leftovers", leftovers),
    ])
}

/// The [`report`] of machine `name`: its worker's `network.inspect`, or
/// this process's own on Linux, as root, for a machine whose calls run
/// here.
#[cfg(feature = "machine")]
fn read(home: &Path, name: &str) -> Outcome {
    use layerfs_machine::route::{diagnostic_connect, DiagnosticOperation, Endpoint};
    use std::time::{Duration, Instant};
    let unsupported = || {
        layerfs_home::reply::outcome::refused(
            "Unsupported",
            "this machine's Sandbox network is read only on Linux, as root",
        )
    };
    if layerfs_machine::runs_here(home, name)? {
        #[cfg(target_os = "linux")]
        if layerfs_sandbox::network::privileged() {
            return report(home);
        }
        return Err(unsupported());
    }
    let saved = layerfs_home::secret::keys::worker_secret(home, name)?.ok_or_else(|| {
        layerfs_home::reply::outcome::refused("Unavailable", "it records no worker endpoint")
    })?;
    let endpoint = Endpoint {
        address: saved.address,
        secret: saved.secret,
    };
    let stop = Instant::now() + Duration::from_secs(5);
    diagnostic_connect(&endpoint, stop).and_then(|worker| {
        worker.diagnose(
            DiagnosticOperation::Network,
            SdkValue::Null,
            &mut |_| Ok(()),
        )
    })
}
