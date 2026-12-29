//! Observational sqlite Store engine entry points, without leases or
//! writable opens (PostgreSQL's are in `backend/postgresql/diagnostic.rs`).
use crate::admin::record::identity::Identity;
/// The project id a project audit takes.
pub use layerfs_history::LayerStackId;
use layerfs_home::reply::outcome::refused;
pub use layerfs_persistence::diagnostic::{
    ConnectionStep, Observation, Options, Outcome, ProjectCoverage, PROJECT_CHECK,
};
/// How long a PostgreSQL connection may take to be made and logged in.
pub use layerfs_persistence::POSTGRESQL_HANDSHAKE;
use layerfs_protocol::sdk::hex;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;

/// Verifies the authoritative same-kernel SQLite file without modifying it.
pub fn verify(
    path: &Path,
    identity: &Identity,
    project: Option<&str>,
    options: Options,
    observer: &mut dyn FnMut(Observation),
) -> Result<bool, SdkRefusal> {
    layerfs_store_service::store::kernel_guard::check(path)
        .map_err(|reason| refused("Unsupported", reason.0))?;
    let handles = layerfs_persistence::SqliteHandles::open_verification(
        path,
        &identity.binding,
        identity.cursor_key,
    )
    .map_err(|error| {
        let cancelled = options
            .cancelled
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed));
        let malformed = matches!(error, layerfs_storage::port::PersistenceError::Malformed);
        // A file that holds another Store's id is refused, but it is not damage:
        // only a file whose own id matches and still fails validation is. A
        // damaged id value reads the same as another Store's id, so the
        // mismatch is named as unchecked, never left to read as no problem
        // found (layerfs-project#285).
        let other_store = malformed
            && !cancelled
            && matches!(
                layerfs_persistence::SqliteHandles::diagnostic_identity(path, &identity.binding),
                Ok(false)
            );
        if other_store {
            observer(Observation::new(
                "store.identity",
                Outcome::Unknown,
                "the file records another Store's identity, or its identity row is damaged; logical integrity checks were not started",
            ));
        } else if malformed && !cancelled {
            observer(Observation::new(
                "store.schema.admission",
                Outcome::Fail,
                "SQLite Store schema or saved authority failed validation",
            ));
        }
        if project.is_none()
            && !matches!(error, layerfs_storage::port::PersistenceError::Busy)
            && !cancelled
        {
            let _ = layerfs_persistence::diagnostic::sqlite_structure(path, options, observer);
        }
        if other_store {
            return refused(
                "Unavailable",
                "SQLite authority admission did not pass: the file records another Store's identity; logical integrity checks were not started",
            );
        }
        open_refusal(error)
    })?;
    handles
        .verify(project, options, observer)
        .map_err(open_refusal)
}

/// The shallow cut of a sqlite Store (call surface 2.0, C14): its file at
/// `path` opened read-only as Store `identity`, its id and schema checked
/// against this build's, and nothing else read. A host that cannot open a
/// sqlite Store is `Unsupported`.
pub fn sqlite_schema(path: &Path, identity: &Identity) -> Result<(), SdkRefusal> {
    layerfs_store_service::store::kernel_guard::check(path)
        .map_err(|reason| refused("Unsupported", reason.0))?;
    layerfs_persistence::SqliteHandles::open_diagnostic(
        path,
        &identity.binding,
        identity.cursor_key,
    )
    .map(drop)
    .map_err(open_refusal)
}

/// Whether the sqlite Store file at `path` records this Store's id, read
/// without the schema checks [`sqlite_schema`] adds.
pub fn sqlite_identity(path: &Path, identity: &Identity) -> Result<bool, SdkRefusal> {
    layerfs_persistence::SqliteHandles::diagnostic_identity(path, &identity.binding)
        .map_err(open_refusal)
}

/// A diagnostic open's refusal: `Busy` when another writer holds the file
/// (it says nothing of its schema or id), [`OLD_STORE`] with the version
/// refusal for a Store of an older schema version, else `Unavailable` with
/// its text.
///
/// [`OLD_STORE`]: crate::admin::status::state::OLD_STORE
pub(super) fn open_refusal(error: layerfs_storage::port::PersistenceError) -> SdkRefusal {
    use layerfs_storage::port::PersistenceError;
    let code = match &error {
        PersistenceError::Busy => "Busy",
        PersistenceError::Refused { status } => match layerfs_persistence::outdated_store(status) {
            Some(known) if known == status => {
                return refused(crate::admin::status::state::OLD_STORE, known)
            }
            _ => "Unavailable",
        },
        _ => "Unavailable",
    };
    refused(code, crate::words::persistence(&error))
}

/// A bounded diagnostic result suitable for forwarding from a worker.
fn mount_rows(rows: Vec<layerfs_persistence::diagnostic::MountHolder>) -> SdkValue {
    let text = |s: Option<String>| s.map_or(SdkValue::Null, SdkValue::text);
    SdkValue::List(
        rows.into_iter()
            .map(|r| {
                SdkValue::map([
                    ("operation", SdkValue::text(hex(&r.operation))),
                    ("scope_id", SdkValue::text(hex(&r.scope))),
                    ("workspace", text(r.workspace)),
                    ("sandbox", text(r.sandbox)),
                    ("machine", text(r.machine)),
                    ("project", text(r.project)),
                    ("branch", text(r.branch)),
                    ("owner_runtime", text(r.owner_runtime)),
                    ("owner_boot", text(r.owner_boot)),
                    ("machine_incarnation", text(r.machine_incarnation)),
                    ("sandbox_generation", text(r.sandbox_generation)),
                    (
                        "state",
                        SdkValue::text(if r.uncertain { "uncertain" } else { "live" }),
                    ),
                ])
            })
            .collect(),
    )
}

/// One bounded page of retained `done` operator-audit rows of the SQLite
/// Store at `path`, read on a diagnostic open. It changes no row and never
/// releases an admission; the live holder view filters these rows out.
pub fn done_audit(
    path: &Path,
    identity: &Identity,
    page: u32,
    limit: u32,
) -> Result<SdkValue, SdkRefusal> {
    layerfs_store_service::store::kernel_guard::check(path)
        .map_err(|reason| refused("Unsupported", reason.0))?;
    let handles = layerfs_persistence::SqliteHandles::open_diagnostic(
        path,
        &identity.binding,
        identity.cursor_key,
    )
    .map_err(|error| {
        refused(
            "Unavailable",
            format!("diagnostic read-only Store open failed: {error}"),
        )
    })?;
    let audit = handles
        .diagnostic_done_audit(page, limit)
        .map_err(|error| {
            refused(
                "Unavailable",
                format!("the retained done audit could not be read: {error}"),
            )
        })?;
    let text = |s: Option<String>| s.map_or(SdkValue::Null, SdkValue::text);
    Ok(SdkValue::map([
        (
            "items",
            SdkValue::List(
                audit
                    .items
                    .into_iter()
                    .map(|row| {
                        SdkValue::map([
                            ("op", SdkValue::text(hex(&row.operation))),
                            ("kind", SdkValue::text(&row.kind)),
                            ("scope_kind", SdkValue::text(&row.scope_kind)),
                            ("scope_id", SdkValue::text(hex(&row.scope))),
                            ("project", text(row.project)),
                            ("branch", text(row.branch)),
                            ("machine", text(row.machine)),
                            ("sandbox", text(row.sandbox)),
                            ("phase", text(row.phase)),
                            ("evidence", text(row.evidence)),
                            ("updated_ms", SdkValue::Int(row.updated_ms)),
                        ])
                    })
                    .collect(),
            ),
        ),
        ("page", SdkValue::Int(i64::from(audit.page))),
        ("limit", SdkValue::Int(i64::from(audit.limit))),
        ("has_more", SdkValue::Bool(audit.has_more)),
    ]))
}

/// Lists the durable mount admissions of the SQLite Store at `path`, read on
/// a diagnostic open. Missing local records are reported by the doctor; this
/// function never releases an admission.
pub fn mount_holders(path: &Path, identity: &Identity) -> Result<SdkValue, SdkRefusal> {
    layerfs_store_service::store::kernel_guard::check(path)
        .map_err(|reason| refused("Unsupported", reason.0))?;
    let handles = layerfs_persistence::SqliteHandles::open_diagnostic(
        path,
        &identity.binding,
        identity.cursor_key,
    )
    .map_err(|error| {
        refused(
            "Unavailable",
            format!("diagnostic read-only Store open failed: {error}"),
        )
    })?;
    handles
        .diagnostic_mounts(None)
        .map(mount_rows)
        .map_err(|error| {
            refused(
                "Unavailable",
                format!("mount admissions could not be read: {error}"),
            )
        })
}

/// Reads a SQLite Store's header format for `store.schema` (`{ version, latest,
/// status, raw, variant }`, or `{ error }` if unreadable).
pub fn sqlite_format_evidence(path: &Path) -> SdkValue {
    use layerfs_persistence::upgrade::{self, UpgradeError};
    match upgrade::sqlite_format_evidence(path) {
        Ok(evidence) => {
            let format = &evidence.format;
            SdkValue::map([
                (
                    "version",
                    format.version.map_or(SdkValue::Null, SdkValue::Int),
                ),
                ("latest", SdkValue::Int(format.latest)),
                ("status", SdkValue::text(format.status.word())),
                ("raw", SdkValue::Int(evidence.raw)),
                ("variant", SdkValue::opt_text(evidence.variant)),
            ])
        }
        Err(error) => {
            let message = match error {
                UpgradeError::InUse(why)
                | UpgradeError::Busy(why)
                | UpgradeError::Unsupported(why)
                | UpgradeError::Failed(why)
                | UpgradeError::Unreachable(why)
                | UpgradeError::Unknown(why) => why,
                UpgradeError::Stopped => "stopped".to_owned(),
            };
            SdkValue::map([("error", SdkValue::text(message))])
        }
    }
}
