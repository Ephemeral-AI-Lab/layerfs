//! Home records and lifecycle calls shared by the inspection surface.
pub mod get;
pub mod init;
#[cfg(unix)]
pub mod relocate;
