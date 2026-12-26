//! Responsibility-scoped implementation modules and reexports.
pub(crate) mod connection;
pub(crate) mod profile;
pub(crate) mod startup;
pub(crate) mod statements;

pub(crate) mod physical;

pub(crate) mod accounting;
pub(crate) mod batch;
pub(crate) mod close;
pub(crate) mod explain;
pub(crate) mod metrics;
#[cfg(all(target_os = "linux", feature = "smb-acl"))]
pub(crate) mod smb;
#[cfg(windows)]
pub(crate) mod windows;
pub(crate) mod workspace;
