//! A PostgreSQL Store from this computer (moved from `store/doctor.rs`):
//! one diagnostic connection, quick, folded into `store.connection` (the
//! failing step in its message and evidence, the host but never the URL),
//! then `store.identity` and `store.format`; then its mount holders. The
//! reach is recorded as `store get` shows it
//! (`layerfs_store::admin::status::observed`). Reaching it from the other
//! machines attached to it is each machine's `store_reach` node.
use super::{mount_holders, schema, Findings, CONNECTION, FORMAT, IDENTITY};
use crate::doctor::probe::Probe;
use crate::doctor::verdict::{Reason, Status, Verdict};
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::admin::record::identity::Identity;
use layerfs_store::admin::record::store::StoreRecord;
use layerfs_store::admin::status::observed::{self, Reach};
use layerfs_store::backend::sqlite::diagnostic::{Observation, Options, Outcome};
use std::path::Path;

/// No call reconnects a Store the doctor cannot prove reachable again.
const UNREACHED: &str = "no proven remedy: `layerfs store connect` with the right address or login reconnects it once its cause is known";

/// Probes PostgreSQL Store `record`.
pub(super) fn probe(probe: &Probe<'_>, record: &StoreRecord, identity: &Identity) -> Verdict {
    let options = Options {
        quick: true,
        deadline: Some(probe.deadline),
        cancelled: None,
    };
    let mut seen = Vec::new();
    let made = layerfs_store::backend::postgresql::diagnostic::postgresql(
        record,
        identity,
        options,
        true,
        &mut |o| seen.push(o),
    );
    if let (Err(error), true) = (&made, seen.is_empty()) {
        observed::record(
            probe.home,
            record.name(),
            None,
            &Reach::failed(&error.message),
        );
        return Verdict::found(
            Status::Error,
            CONNECTION,
            format!("this computer cannot connect: {}", error.message),
        )
        .evidence(SdkValue::map([("step", SdkValue::text("login"))]))
        .no_fix(UNREACHED);
    }
    if let Some(verdict) = fold(probe.home, record, &seen, probe.expired()) {
        return verdict;
    }
    if probe.options.full && record.text("blob_namespace").is_some() {
        if let Err(error) =
            layerfs_store::backend::postgresql::diagnostic::verify_payloads(record, probe.deadline)
        {
            if probe.expired() {
                return Verdict::unchecked(Reason::Timeout, Some(CONNECTION));
            }
            return Verdict::found(Status::Error,if error.code=="Integrity"{FORMAT}else{CONNECTION},error.message)
                .no_fix("check object storage access and restore missing or damaged packs from a matching backup");
        }
    }
    here(probe, record);
    let mut findings = Findings::default();
    match findings.see(mount_holders::postgresql(probe, record)) {
        Some(verdict) => verdict,
        None => findings.end(),
    }
}

/// Records this computer's reach of `record` (spec v23 V23-9), with its
/// latency and the server's version. The diagnostic has just reached the
/// Store, so a second connection that only ran out of this probe's budget
/// proves nothing about reach and records nothing: on a slow server it
/// would otherwise show the Store as unreached.
fn here(probe: &Probe<'_>, record: &StoreRecord) {
    use layerfs_store::backend::postgresql::{check, connect};
    if probe.expired() {
        return;
    }
    let checked =
        connect::selection(record).and_then(|pg| check::check_before(record, &pg, probe.deadline));
    if checked.is_err() && probe.expired() {
        return;
    }
    observed::record(probe.home, record.name(), None, &Reach::of(&checked));
}

/// The step id `o` gives, without its `store.connection.` prefix.
fn step(o: &Observation) -> &str {
    o.id.strip_prefix("store.connection.").unwrap_or(o.id)
}

/// The connection steps as `store.connection`, then `store.identity` and
/// `store.format`, whatever order the steps ran in: the first finding. A
/// connection the handshake limit cut while the budget had time left
/// (`expired` false) is a server that did not answer.
fn fold(home: &Path, record: &StoreRecord, seen: &[Observation], expired: bool) -> Option<Verdict> {
    let host = record
        .text("url")
        .and_then(|url| layerfs_store::backend::postgresql::connect::target(url).ok())
        .map(|(host, port, _)| format!("{host}:{port}"))
        .unwrap_or_default();
    let bookkeeping = [
        "schema",
        "identity",
        "read",
        "tls",
        "cancellation.release",
        "close",
    ];
    let steps = || seen.iter().filter(|o| !bookkeeping.contains(&step(o)));
    let failed = steps().find(|o| o.outcome == Outcome::Fail);
    let unknown = steps().find(|o| o.outcome == Outcome::Unknown);
    let evidence = |o: &Observation| {
        SdkValue::map([
            ("step", SdkValue::text(step(o))),
            ("host", SdkValue::text(host.as_str())),
        ])
    };
    let unreached = |message: String, evidence: SdkValue| {
        observed::record(home, record.name(), None, &Reach::failed(&message));
        Some(
            Verdict::found(Status::Error, CONNECTION, message)
                .evidence(evidence)
                .no_fix(UNREACHED),
        )
    };
    match (failed, unknown) {
        (Some(o), _) => {
            let message = format!(
                "this computer is refused by the server at {host}: {}",
                o.message
            );
            return unreached(message, evidence(o));
        }
        (None, Some(o)) if step(o) == "cancelled" && expired => {
            return Some(Verdict {
                message: Some(o.message.clone()),
                ..Verdict::unchecked(Reason::Timeout, Some(CONNECTION))
            });
        }
        (None, Some(o)) if step(o) == "cancelled" => {
            let limit = layerfs_store::backend::sqlite::diagnostic::POSTGRESQL_HANDSHAKE.as_secs();
            let message = format!(
                "this computer cannot reach the server at {host}: it did not answer within {limit} s (connect and login)"
            );
            let seconds = i64::try_from(limit).unwrap_or(i64::MAX);
            let evidence = SdkValue::map([
                ("step", SdkValue::text("handshake")),
                ("host", SdkValue::text(host.as_str())),
                ("seconds", SdkValue::Int(seconds)),
            ]);
            return unreached(message, evidence);
        }
        (None, Some(o)) => {
            let message = format!(
                "this computer cannot reach the server at {host}: {}",
                o.message
            );
            return unreached(message, evidence(o));
        }
        (None, None) if steps().any(|o| step(o) == "authentication") => {}
        (None, None) => {
            return Some(Verdict {
                message: Some("the connection gave no answer".to_owned()),
                ..Verdict::unchecked(Reason::Lost, Some(CONNECTION))
            })
        }
    }
    for (id, of) in [
        (IDENTITY, &["identity", "read"][..]),
        (FORMAT, &["schema"][..]),
    ] {
        for o in seen.iter().filter(|o| of.contains(&step(o))) {
            match o.outcome {
                Outcome::Pass | Outcome::Skipped => {}
                Outcome::Unknown => {
                    return Some(Verdict {
                        message: Some(o.message.clone()),
                        ..Verdict::unchecked(Reason::Lost, Some(id))
                    })
                }
                // no remedy: backup refuses a PostgreSQL Store and restore
                // makes only sqlite
                Outcome::Fail if id == IDENTITY => return Some(Verdict::found(
                    Status::Error,
                    id,
                    o.message.clone(),
                )
                .evidence(SdkValue::map([("step", SdkValue::text(step(o)))]))
                .no_fix(
                    "reconnect to the intended database, or restore it with PostgreSQL's own tools",
                )),
                Outcome::Fail => {
                    return Some(Verdict::found(Status::Error, id, o.message.clone())
                        .evidence(SdkValue::map([("step", SdkValue::text(step(o)))]))
                        .no_fix(format!(
                            "{}; restore it with PostgreSQL's own tools",
                            schema::HINT
                        )));
                }
            }
        }
    }
    None
}
