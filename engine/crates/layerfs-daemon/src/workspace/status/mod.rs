//! Workspace reads: status, listings, dirty and changed views, doctor and
//! observation tokens.
pub(crate) mod changed;
pub(crate) mod cleanup;
pub(crate) mod dirty;
pub(crate) mod doctor;
pub(crate) mod get;
pub(crate) mod list;
pub(crate) mod observation;
mod scoped;
