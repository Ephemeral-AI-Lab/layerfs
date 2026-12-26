//! Observational PostgreSQL Store engine entry points, without leases or
//! writable opens; credentials are resolved only here.
use crate::admin::record::{identity::Identity, store::StoreRecord};
use layerfs_home::reply::outcome::refused;
use layerfs_persistence::diagnostic::{Observation, Options, Outcome};
use layerfs_protocol::sdk::SdkRefusal;

/// Diagnoses a registered PostgreSQL Store, resolving credentials only here.
pub fn postgresql(
    record: &StoreRecord,
    identity: &Identity,
    options: Options,
    connection_only: bool,
    observer: &mut dyn FnMut(Observation),
) -> Result<(), SdkRefusal> {
    let selected = crate::backend::postgresql::connect::selection(record)?;
    let selection = selected.persistence()?;
    if connection_only {
        return layerfs_persistence::diagnostic::postgresql_connection(
            &selection,
            &identity.binding,
            options,
            &mut layerfs_os::network::resolve_all_within,
            observer,
        )
        .map_err(|_| {
            refused(
                "Unavailable",
                "PostgreSQL connection diagnosis did not complete",
            )
        });
    }
    open_admitted(&selection, identity, options, observer)?
        .diagnose(options, observer)
        .map_err(|_| refused("Unavailable", "PostgreSQL Store integrity diagnosis did not complete; credentials and driver error text omitted"))
}

/// Authenticate Hybrid payloads against the pinned PostgreSQL catalog.
pub fn verify_payloads(
    record: &StoreRecord,
    deadline: std::time::Instant,
) -> Result<(), SdkRefusal> {
    use layerfs_storage::port::PersistenceError;
    let handles = catalog_before(record, deadline)?;
    handles.verify_payloads(Options{quick:false,deadline:Some(deadline),cancelled:None})
        .map_err(|error|match error{
            PersistenceError::Malformed=>refused("Integrity","Hybrid payload digest, length or PostgreSQL directory mismatch"),
            PersistenceError::Missing=>refused("Integrity","Hybrid payload is missing from object storage"),
            _=>refused("Unavailable","Hybrid payload verification could not reach object storage or complete the catalog scan")
        })
}
/// Opens and validates a read-only Store with an absolute deadline that
/// stays in effect for the catalog reads made through its handles.
pub fn catalog_before(
    record: &StoreRecord,
    deadline: std::time::Instant,
) -> Result<layerfs_persistence::PostgresHandles, SdkRefusal> {
    let identity = crate::admin::record::identity::identity_in(record)?;
    let pg = crate::backend::postgresql::connect::selection(record)?;
    let selection = pg.persistence()?;
    layerfs_persistence::PostgresHandles::open_diagnostic(
        &selection,
        &identity.binding,
        identity.cursor_key,
        Some(deadline),
        &mut layerfs_os::network::resolve_all_within,
    )
    .map_err(|_| {
        refused(
            "Unavailable",
            "the PostgreSQL read-only catalog did not open",
        )
    })
}

/// The read-only, admitted open of the PostgreSQL Store `selection` names
/// as Store `identity`: one connection and authority preflight, then the
/// pinned open the audits read through.
fn open_admitted(
    selection: &layerfs_persistence::PostgresSelection,
    identity: &Identity,
    options: Options,
    observer: &mut dyn FnMut(Observation),
) -> Result<layerfs_persistence::PostgresHandles, SdkRefusal> {
    let admission = options
        .deadline
        .unwrap_or_else(|| std::time::Instant::now() + std::time::Duration::from_secs(10));
    let mut identity_confirmed = false;
    let mut admitted = true;
    observer(Observation::new("store.admission.interval", Outcome::Pass, "independent read-only connection/authority preflight; logical audit uses a subsequent independently validated pinned snapshot"));
    layerfs_persistence::diagnostic::postgresql_connection(
        selection,
        &identity.binding,
        Options {
            deadline: Some(admission),
            ..options
        },
        &mut layerfs_os::network::resolve_all_within,
        &mut |observation| {
            if observation.id == "store.connection.identity" && observation.outcome == Outcome::Pass
            {
                identity_confirmed = true;
            }
            if observation.id != "store.connection.tls" && observation.outcome != Outcome::Pass {
                admitted = false;
            }
            observer(observation);
        },
    )
    .map_err(|_| {
        refused(
            "Unavailable",
            "PostgreSQL read-only admission did not complete",
        )
    })?;
    if !admitted || !identity_confirmed {
        return Err(refused("Unavailable","PostgreSQL authority/access admission did not pass; logical integrity checks were not started"));
    }
    layerfs_persistence::PostgresHandles::open_diagnostic_admitted(
            selection,
            &identity.binding,
            identity.cursor_key,
            options.deadline,
            admission,
            &mut layerfs_os::network::resolve_all_within,
            options.cancelled,
        )
        .map_err(|error| {
            if options.cancelled.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed)) {
                observer(Observation::new("store.admission.cancelled", Outcome::Unknown, "pinned-open connection or schema admission cancelled; logical integrity audit did not start"));
            }
            if matches!(error, layerfs_storage::port::PersistenceError::Malformed) {
                observer(Observation::new("store.schema.admission", Outcome::Fail,
                    "PostgreSQL Store schema or saved authority failed validation"));
            }
            refused(
                "Unavailable",
                "PostgreSQL read-only Store open failed; credentials and driver error text omitted",
            )
        })
}

/// Verifies all stored data or the named project's closure in an admitted view.
pub fn verify(
    record: &StoreRecord,
    identity: &Identity,
    project: Option<&str>,
    options: Options,
    observer: &mut dyn FnMut(Observation),
) -> Result<bool, SdkRefusal> {
    let selected = crate::backend::postgresql::connect::selection(record)?;
    let selection = selected.persistence()?;
    open_admitted(&selection, identity, options, observer)?
        .verify(project, options, observer)
        .map_err(|_| refused("Unavailable", "PostgreSQL audit did not complete"))
}
