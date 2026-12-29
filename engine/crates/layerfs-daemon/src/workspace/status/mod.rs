//! Workspace reads: status, listings, dirty and changed views, doctor and
//! observation tokens.
pub(crate) mod changed;
pub(crate) mod doctor;
pub(crate) mod get;
mod gone;
pub(crate) mod list;
pub(crate) mod observation;
mod pass;
mod places;
#[cfg(windows)]
mod windows;
