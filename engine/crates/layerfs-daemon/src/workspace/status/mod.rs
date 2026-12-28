//! Workspace reads: status, listings, dirty and changed views, doctor and
//! observation tokens.
pub(crate) mod changed;
pub use changed::is_hidden;
pub(crate) mod dirty;
pub(crate) mod doctor;
pub(crate) mod get;
mod gone;
pub(crate) mod list;
pub(crate) mod observation;
mod pass;
mod places;
