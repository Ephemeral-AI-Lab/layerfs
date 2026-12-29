//! Daemon startup: command line, configuration, serving assembly, the Store
//! install and the lifecycle owner.
pub(crate) mod cli;
#[cfg(unix)]
pub(crate) mod config;
#[cfg(any(unix, all(windows, feature = "windows-service")))]
pub(crate) mod idle;
pub(crate) mod install;
pub(crate) mod lifecycle;
pub(crate) mod serving;
pub(crate) mod session;
#[cfg(all(windows, feature = "windows-service"))]
pub mod windows;
