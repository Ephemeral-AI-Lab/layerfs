//! A sqlite Store reached where it lives (moved from `store/doctor.rs`):
//! on this computer for a machine whose calls run here, through its
//! machine's worker ([`super::worker`]) elsewhere. The shallow cut gives
//! `store.connection`, `store.identity` and `store.format`; its rows give
//! the mount holders; its heads, against each bucket link, `store.backup`.
use super::{mount_holders, schema, worker, Findings, BACKUP, CONNECTION, FORMAT, IDENTITY};
use crate::doctor::probe::Probe;
use crate::doctor::verdict::{Reason, Status, Verdict};
use layerfs_home::disk::paths;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store::admin::record::identity::Identity;
use layerfs_store::admin::record::store::StoreRecord;
use layerfs_store::admin::route::executor::{self, Executor};

/// Probes sqlite Store `record`.
pub(super) fn probe(probe: &Probe<'_>, record: &StoreRecord, identity: &Identity) -> Verdict {
    let name = record.name();
    let machine = record.machine().unwrap_or_default();
    let heads = !record.links().is_empty();
    let found = match executor::on_machine_read(probe.home, &machine) {
        Ok(Executor::Local) => Ok(worker::shallow(
            &paths::store_file(probe.home, name),
            identity,
            heads,
        )),
        Ok(Executor::Worker(_)) => worker::ask(
            probe,
            (name, &machine),
            identity,
            vec![("heads", SdkValue::Bool(heads))],
        ),
        Err(error) => Err(error),
    };
    let found = match found {
        Ok(found) => found,
        Err(error) => return unreached(&machine, &error),
    };
    if let Some(verdict) = reached(&found, &machine) {
        return verdict;
    }
    let mut findings = Findings::default();
    let holders = mount_holders::sqlite(probe, record, found.get("mount_holders"));
    if let Some(verdict) = findings.see(holders) {
        return verdict;
    }
    if heads {
        if let Some(verdict) = findings.see(backups(record, &found)) {
            return verdict;
        }
    }
    findings.end()
}

/// Its machine did not answer: `busy` is waited out, never repaired; any
/// other refusal fails the connection, and the machine's own node says why.
fn unreached(machine: &str, error: &SdkRefusal) -> Verdict {
    let message = format!("machine {machine} did not answer: {}", error.message);
    if error.code == "Busy" {
        return Verdict {
            message: Some(message),
            ..Verdict::unchecked(Reason::Busy, Some(CONNECTION))
        };
    }
    Verdict::found(Status::Error, CONNECTION, message)
        .evidence(SdkValue::map([
            ("machine", SdkValue::text(machine)),
            ("code", SdkValue::text(error.code.as_str())),
        ]))
        .no_fix(format!(
            "a diagnostic repairs nothing: the machine's own node (`layerfs machine doctor {machine}`) says why it does not answer"
        ))
}

/// The shallow cut's first finding, of the connection, the id and the
/// format; None when all three pass.
fn reached(found: &SdkValue, machine: &str) -> Option<Verdict> {
    let text = |key: &str| found.get_text(key).map(str::to_owned);
    let on = || ("machine", SdkValue::text(machine));
    if found.get("found") != Some(&SdkValue::Bool(true)) {
        let message = format!("machine {machine} has no file where its record says");
        let evidence = SdkValue::map([("reason", SdkValue::text("missing")), on()]);
        // no in-place restore: `backup restore` protects the recorded Store
        // from replacement it cannot prove unchanged
        return Some(Verdict::found(Status::Error, CONNECTION, message).evidence(evidence).no_fix(
            "no call restores the file in place: check the machine's mounts first if it may come back, else restore a backup under a new Store name; `layerfs store remove` deletes its record and every project record in it",
        ));
    }
    if let Some(why) = text("unsupported") {
        let message = format!("machine {machine} cannot open a sqlite Store: {why}");
        let evidence = SdkValue::map([("reason", SdkValue::text("unsupported")), on()]);
        return Some(
            Verdict::found(Status::Error, CONNECTION, message)
                .evidence(evidence)
                .no_fix("this build or kernel cannot open it; nothing to run"),
        );
    }
    // a file another writer holds: its id and format were not read
    if let Some(why) = text("busy") {
        return Some(Verdict {
            message: Some(why),
            ..Verdict::unchecked(Reason::Busy, Some(CONNECTION))
        });
    }
    // a file of another Store is `store.identity`, and its format is then
    // not checked (conformance R4 F4)
    if let Some(why) = text("identity_error") {
        let message = format!("its file records another Store's id than its record: {why}");
        let evidence = SdkValue::map([("reason", SdkValue::text("id_differs")), on()]);
        return Some(
            Verdict::found(Status::Error, IDENTITY, message)
                .evidence(evidence)
                .no_fix("replacing the file in place can destroy the Store whose id it holds: restore a backup under a new name, or move the right file back by hand"),
        );
    }
    let format = found.get("format");
    if let Some(why) = text("outdated") {
        let reason = ("reason", SdkValue::text("outdated"));
        return Some(
            Verdict::found(
                Status::Error,
                FORMAT,
                format!("its file is of an older format: {why}"),
            )
            .evidence(schema::with_format(vec![reason, on()], format))
            .no_fix("no remedy is proven yet: `layerfs store upgrade` brings an older format to this build's, and has no proof test"),
        );
    }
    if let Some(why) = text("schema_error") {
        let reason = ("reason", SdkValue::text("schema_unreadable"));
        let message = format!("its file does not open with the schema this build reads: {why}");
        // replacing the file in place can discard newer data
        return Some(
            Verdict::found(Status::Error, FORMAT, message)
                .evidence(schema::with_format(vec![reason, on()], format))
                .no_fix(schema::HINT),
        );
    }
    None
}

/// `store.backup`: each bucket link's heads against the Store's now; a
/// backup that is behind is a notice, naming every bucket behind. Heads
/// that cannot be read say nothing of a backup and give no finding.
fn backups(record: &StoreRecord, found: &SdkValue) -> Verdict {
    let Some(now) = found.get_text("heads") else {
        return Verdict::ok();
    };
    let behind: Vec<String> = (record.links().into_iter())
        .filter(|(_, link)| link.heads().is_some_and(|then| then != now))
        .map(|(bucket, _)| bucket)
        .collect();
    let Some(first) = behind.first() else {
        return Verdict::ok();
    };
    let message = match behind.len() {
        1 => format!("its backup in {first} is behind"),
        n => format!("its backups in {n} buckets are behind, {first} first"),
    };
    let buckets = behind.iter().map(SdkValue::text).collect();
    Verdict::found(Status::Notice, BACKUP, message)
        .evidence(SdkValue::map([("buckets", SdkValue::List(buckets))]))
}
