//! Pure control-slot values, observed by the integration tests in `tests/`.
//!
//! `#[doc(hidden)]` keeps this module out of rustdoc; it is not access
//! control. The values are the daemon's state machine with no I/O seam, so
//! the only place a test can reach them is a re-export: product `src/` may
//! not carry a test-only `cfg` attribute (the product-boundary guard rejects
//! it). Keep the documented `application` exports to the startup API
//! (`Application`, `ApplicationError`, `ConnectionFailure`); anything a test
//! reads belongs here, behind this module's one name.

#[doc(hidden)]
pub use super::connection::slots::{recovery_request, SlotCounts, SlotTicket, Slots};
#[doc(hidden)]
pub use super::startup::serving::service as serving_service;
#[doc(hidden)]
pub use super::table::Table;
#[doc(hidden)]
pub use layerfs_os::process::heap::{run as trim_after_quiet, Quiet};
