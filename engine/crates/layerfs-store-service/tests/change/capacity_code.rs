//! A Store port's definite refusal for lack of space reaches an SDK file
//! write as `Capacity`, not `Unknown` (#379). `Unknown` would also keep the
//! call's private Workspace. A busy Store's refusal is `Busy` the same way.
use layerfs_history::HistoryError;
use layerfs_storage::{port::PersistenceError, StorageError};
use layerfs_store_service::{filesystem::change::mutation::failure, store::PortError};
use layerfs_vfs::WorkspaceError;
use std::sync::Arc;

fn service(error: PortError) -> WorkspaceError {
    WorkspaceError::Service(Box::new(Arc::new(error)))
}

#[test]
fn a_history_capacity_refusal_is_capacity() {
    let refusal = failure(service(PortError::History(HistoryError::Capacity(
        "persistence",
    ))));
    assert_eq!(refusal.code, "Capacity");
}

#[test]
fn a_storage_capacity_refusal_is_capacity() {
    let storage = StorageError::from(PersistenceError::Refused {
        status: "Capacity".to_owned(),
    });
    assert_eq!(
        failure(service(PortError::Storage(storage))).code,
        "Capacity"
    );
}

#[test]
fn a_busy_store_port_is_busy() {
    let port = |error| failure(service(error)).code;
    assert_eq!(port(PortError::History(HistoryError::Busy)), "Busy");
    assert_eq!(port(PortError::Storage(StorageError::Busy)), "Busy");
}

#[test]
fn other_port_failures_stay_unknown() {
    let unknown = failure(service(PortError::History(HistoryError::UnknownOutcome)));
    assert_eq!(unknown.code, "Unknown");
    assert_eq!(failure(service(PortError::Poisoned)).code, "Unknown");
    let uncertain = StorageError::from(PersistenceError::Uncertain);
    assert_eq!(
        failure(service(PortError::Storage(uncertain))).code,
        "Unknown"
    );
}
