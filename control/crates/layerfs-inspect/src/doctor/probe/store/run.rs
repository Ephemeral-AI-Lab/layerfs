//! Runs the store node's checks in probe order.
use super::super::Probe;
use super::{leftovers, postgresql, sqlite};
use crate::doctor::verdict::{Status, Verdict};
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::admin::record::identity::{self, Identity};
use layerfs_store::admin::record::store::{StoreRecord, StoreRef};
use std::path::Path;

/// The Store cannot be connected to or logged in to.
pub const CONNECTION: &str = "store.connection";
/// Its id does not match its record.
pub const IDENTITY: &str = "store.identity";
/// Its format is not this build's.
pub const FORMAT: &str = "store.format";
/// A mount holder this home owns is not live (Ephemeral-AI-Lab/layerfs#748).
pub const MOUNT_HOLDERS: &str = "store.mount_holders";
/// A linked bucket's backup is behind.
pub const BACKUP: &str = "store.backup";
/// A dead owner's `op` or a leftover waits for a maintenance call.
pub const LEFTOVERS: &str = "store.leftovers";

/// Probes Store `probe.node`.
pub fn probe(probe: &Probe<'_>) -> Verdict {
    let name = probe.node.id.name.as_str();
    let (record, identity) = match resolve(probe.home, name) {
        Ok(found) => found,
        Err(verdict) => return *verdict,
    };
    let reached = match record.store_ref() {
        Ok(StoreRef::Postgres { .. }) => postgresql::probe(probe, &record, &identity),
        Ok(StoreRef::Sqlite { .. }) => sqlite::probe(probe, &record, &identity),
        Err(refusal) => Verdict::found(
            Status::Error,
            CONNECTION,
            format!("its record names no place to reach it: {}", refusal.message),
        )
        .evidence(SdkValue::map([("code", SdkValue::text(&refusal.code))]))
        .no_fix("this build reads no address or machine in its record"),
    };
    // the last check, from the record: a warning outranks a notice
    if !matches!(reached.status, Status::Ok | Status::Notice) {
        return reached;
    }
    match leftovers::check(probe.home, &record) {
        left if left.status == Status::Ok => reached,
        left => left,
    }
}

/// The first finding of checks run in order: an error, warning or
/// `not_checked` ends the probe at once; the first notice is kept and
/// answered when nothing worse follows.
#[derive(Default)]
pub(crate) struct Findings {
    notice: Option<Verdict>,
}

impl Findings {
    /// `verdict` when it ends the probe; a notice is kept.
    pub(crate) fn see(&mut self, verdict: Verdict) -> Option<Verdict> {
        match verdict.status {
            Status::Ok => None,
            Status::Notice => {
                self.notice.get_or_insert(verdict);
                None
            }
            _ => Some(verdict),
        }
    }

    /// The verdict once every check passed: the first notice, else `ok`.
    pub(crate) fn end(self) -> Verdict {
        self.notice.unwrap_or_else(Verdict::ok)
    }
}

/// The Store's record and the id it saves; a record that cannot be used
/// is the probe's verdict. Its record checks have no remedy: an
/// unreadable or foreign record is not proof the Store is gone, and
/// `store remove` would delete it and every project in it.
fn resolve(home: &Path, name: &str) -> Result<(StoreRecord, Identity), Box<Verdict>> {
    let record = StoreRecord::of(home, name).map_err(|error| {
        let message = format!(
            "its record cannot be read ({}): {}",
            error.code, error.message
        );
        Verdict::found(Status::Error, CONNECTION, message)
            .evidence(SdkValue::map([("code", SdkValue::text(&error.code))]))
            .no_fix("an unreadable record is not proof the Store is gone, and `store remove` would delete it with every project in it")
    })
    .map_err(Box::new)?;
    let version = match record.field("v") {
        Some(SdkValue::Int(v)) => Some(*v),
        _ => None,
    };
    let version_matches = version == Some(layerfs_home::disk::RECORD_VERSION);
    let name_matches = record.text("name") == Some(name);
    if !version_matches || !name_matches {
        let evidence = SdkValue::map([
            ("name_matches", SdkValue::Bool(name_matches)),
            ("version_matches", SdkValue::Bool(version_matches)),
        ]);
        return Err(Box::new(Verdict::found(
            Status::Error,
            IDENTITY,
            "its record's name or version is not this Store's",
        )
        .evidence(evidence)
        .no_fix("the record may be another build's or another Store's, and removing it could lose a Store")));
    }
    if let Err(error) = record.kind() {
        let message = format!(
            "its record names no engine LayerFS writes: {}",
            error.message
        );
        return Err(Box::new(
            Verdict::found(Status::Error, CONNECTION, message)
                .evidence(SdkValue::map([(
                    "reason",
                    SdkValue::text("engine_unsupported"),
                )]))
                .no_fix("this build opens no Store of that engine; use the build that wrote it"),
        ));
    }
    match identity::identity_in(&record) {
        Ok(identity) => Ok((record, identity)),
        Err(error) => Err(Box::new(Verdict::found(
            Status::Error,
            IDENTITY,
            format!("its record's saved id is not valid: {}", error.message),
        )
        .evidence(SdkValue::map([("reason", SdkValue::text("id_invalid"))]))
        .no_fix(
            "the id is the Store's identity: only a backup or the authoritative copy restores it",
        ))),
    }
}
