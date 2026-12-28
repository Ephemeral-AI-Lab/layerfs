//! The `format` section of `store get --with format` and each `store list
//! --with format` item (#804 §2): `{ version, latest, status, fix }`, read
//! from a sqlite Store's header on a raw read-only connection (through its
//! machine's worker, [`crate::upgrade::FORMAT_OP`], when its calls run
//! there) or with one `SELECT` on a PostgreSQL Store. It starts nothing (no
//! machine start, no Store open), so it answers for a Store this build
//! refuses to open.
//!
//! A Store whose format could not be read (its machine is stopped or does
//! not answer, its worker is of an earlier build, its server does not
//! answer, its file is not there) answers status `unknown` with a null
//! version and fix, as `--with live` answers a Store it could not read
//! `unknown`. A `store list` asks a machine or a PostgreSQL server that did
//! not answer once ([`server`]): its other Stores answer `unknown` without
//! being asked (#1287).
use crate::admin::maintenance::upgrade::FORMAT_OP;
use crate::admin::record::store::{StoreRecord, StoreRef};
use crate::admin::route::executor::{self, Executor};
use layerfs_home::disk::paths;
use layerfs_home::reply::outcome::shell_word;
use layerfs_persistence::upgrade::{
    postgresql_format, sqlite_format, Format, FormatStatus, UpgradeError, POSTGRESQL_BEFORE_2_0,
    POSTGRESQL_LATEST, SQLITE_LATEST,
};
use layerfs_protocol::sdk::SdkValue;
use std::path::Path;

/// The status word of a format that could not be read.
pub const UNKNOWN: &str = "unknown";

/// The section of `format` of Store `store`, with its fix: `layerfs store
/// upgrade <store>` when outdated, `store disconnect` (which keeps the data)
/// for an unsupported PostgreSQL Store, else none. An unsupported sqlite
/// Store has none, as `store remove` would delete a file another LayerFS
/// version can still read (#1706), and neither has a Store written before
/// LayerFS 2.0.0, which an earlier release upgrades (#1704).
pub fn section(format: &Format, store: &str, postgresql: bool) -> SdkValue {
    let fix = |call: &str| SdkValue::text(format!("layerfs store {call} {}", shell_word(store)));
    let before_2_0 = |version| POSTGRESQL_BEFORE_2_0.contains(&version);
    let fix = match (format.status, postgresql) {
        (FormatStatus::Outdated, _) => fix("upgrade"),
        (FormatStatus::Unsupported, true) if !format.version.is_some_and(before_2_0) => {
            fix("disconnect")
        }
        (FormatStatus::Unsupported | FormatStatus::Current | FormatStatus::Newer, _) => {
            SdkValue::Null
        }
    };
    SdkValue::map([
        (
            "version",
            format.version.map_or(SdkValue::Null, SdkValue::Int),
        ),
        ("latest", SdkValue::Int(format.latest)),
        ("status", SdkValue::text(format.status.word())),
        ("fix", fix),
    ])
}

/// The section of a format that could not be read, `latest` being the
/// engine's.
pub fn unknown(latest: i64) -> SdkValue {
    SdkValue::map([
        ("version", SdkValue::Null),
        ("latest", SdkValue::Int(latest)),
        ("status", SdkValue::text(UNKNOWN)),
        ("fix", SdkValue::Null),
    ])
}

/// The section of the sqlite Store file at `path`, Store `store`'s.
pub fn sqlite_file(path: &Path, store: &str) -> SdkValue {
    if !path.is_file() {
        return unknown(SQLITE_LATEST);
    }
    match sqlite_format(path) {
        Ok(format) => section(&format, store, false),
        Err(_) => unknown(SQLITE_LATEST),
    }
}

/// The server Store `record`'s format read waits on: a sqlite Store's
/// machine, a PostgreSQL Store's host and port, as
/// `postgresql://<host>:<port>`; none for a record this build does not read
/// or a URL that does not read. A `store list` probes the Stores of one
/// server in turn, and the servers at the same time.
pub fn server(record: &StoreRecord) -> Option<String> {
    match record.store_ref() {
        Ok(StoreRef::Sqlite { machine, .. }) => Some(machine.clone()),
        Ok(StoreRef::Postgres { .. }) => {
            let url = record.text("url")?;
            let (host, port, _) = crate::backend::postgresql::connect::target(url).ok()?;
            Some(format!("postgresql://{host}:{port}"))
        }
        Err(_) => None,
    }
}

/// The section of Store `record` where it lives. `unanswered` holds the
/// machines and PostgreSQL servers ([`server`]) that did not answer
/// already (a `store list` asks each once).
pub fn of(home: &Path, record: &StoreRecord, unanswered: &mut Vec<String>) -> SdkValue {
    let store = record.name();
    match record.store_ref() {
        Ok(StoreRef::Postgres { .. }) => {
            let server = server(record);
            if server.iter().any(|gone| unanswered.contains(gone)) {
                return unknown(POSTGRESQL_LATEST);
            }
            let read = crate::admin::record::store::url(record).and_then(|url| {
                let schema = crate::admin::maintenance::upgrade::postgresql_schema(record)?;
                Ok((url, schema))
            });
            match read.map(|(url, schema)| postgresql_format(&url, &schema)) {
                Ok(Ok(format)) => section(&format, store, true),
                // no server answered the dial: the server's other Stores
                // would wait the same. A server that answered with an
                // error (a login, a database) is asked again for each
                Ok(Err(UpgradeError::Unreachable(_))) => {
                    unanswered.extend(server);
                    unknown(POSTGRESQL_LATEST)
                }
                _ => unknown(POSTGRESQL_LATEST),
            }
        }
        Ok(store_ref @ StoreRef::Sqlite { machine, .. }) => {
            if unanswered.iter().any(|gone| gone == machine) {
                return unknown(SQLITE_LATEST);
            }
            let read = match executor::plan(home, store_ref) {
                Ok(Executor::Local) => return sqlite_file(&paths::store_file(home, store), store),
                Ok(Executor::Worker(mut worker)) => {
                    let request = SdkValue::map([("store", SdkValue::text(store))]);
                    worker.read(FORMAT_OP, request, executor::READ)
                }
                Err(refusal) => Err(refusal),
            };
            match read {
                Ok(section) if section.get("status").is_some() => section,
                Ok(_) => unknown(SQLITE_LATEST),
                Err(refusal) => {
                    // a worker of an earlier build answers the op unknown;
                    // only a machine that did not answer is not asked again
                    if refusal.code == "Unavailable" {
                        unanswered.push(machine.clone());
                    }
                    unknown(SQLITE_LATEST)
                }
            }
        }
        // a kind this build does not read has no format it can name
        Err(_) => SdkValue::Null,
    }
}

/// The format evidence (#804 §2): `{ version, latest, status, raw,
/// variant }`, the format with the raw encoding (`user_version`, or
/// `history_meta.schema_version`) and the recorded-source variant.
fn format_evidence(evidence: &layerfs_persistence::upgrade::FormatEvidence) -> SdkValue {
    let format = &evidence.format;
    SdkValue::map([
        (
            "version",
            format.version.map_or(SdkValue::Null, SdkValue::Int),
        ),
        ("latest", SdkValue::Int(format.latest)),
        ("status", SdkValue::text(format.status.word())),
        ("raw", SdkValue::Int(evidence.raw)),
        ("variant", SdkValue::opt_text(evidence.variant.clone())),
    ])
}

/// The engine's words for a format it could not read.
fn upgrade_error(error: &layerfs_persistence::upgrade::UpgradeError) -> String {
    use layerfs_persistence::upgrade::UpgradeError;
    match error {
        UpgradeError::InUse(why)
        | UpgradeError::Busy(why)
        | UpgradeError::Unsupported(why)
        | UpgradeError::Failed(why)
        | UpgradeError::Unreachable(why)
        | UpgradeError::Unknown(why) => why.clone(),
        UpgradeError::Stopped => crate::upgrade::STOPPED.to_owned(),
    }
}

/// The format of the sqlite Store file at `path` from its header alone,
/// whatever this build makes of it.
pub fn sqlite_evidence(path: &std::path::Path) -> SdkValue {
    match layerfs_persistence::upgrade::sqlite_format_evidence(path) {
        Ok(evidence) => format_evidence(&evidence),
        Err(error) => SdkValue::map([("error", SdkValue::text(upgrade_error(&error)))]),
    }
}
