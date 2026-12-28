//! Production direct-Store daemon startup/control, with no command supervisor.
pub(crate) mod connection;
mod failure;
#[doc(hidden)]
pub mod internals;
pub(crate) mod observed;
pub(crate) mod startup;
pub use connection::retained::{RetainedFailure, RetainedSnapshot};
pub use failure::{ApplicationError, ConnectionFailure};
#[cfg(windows)]
pub use layerfs_protocol::provision::daemon_setup::IDLE_EXIT_MARKER as IDLE_EXIT;
pub(crate) use observed::records::{commit_parts, namespace_values, save_values, storage_values};
pub use observed::resources::{ResourceDiagnosticError, ResourceFailure, ResourceObservation};
#[cfg(windows)]
pub use startup::cli::NEW_SESSION;
#[cfg(unix)]
pub use startup::cli::{main, NEW_SESSION};
#[cfg(unix)]
pub use startup::idle::IDLE_EXIT;
pub use startup::lifecycle::Application;
#[cfg(all(windows, feature = "windows-service"))]
pub use startup::windows;
mod table;
