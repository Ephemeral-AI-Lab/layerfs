//! `lima` (`limactl`, `vmType: vz`, macOS only).
#[cfg(unix)]
mod adapter;
#[cfg(unix)]
pub(crate) mod lifecycle;
#[cfg(unix)]
pub(crate) mod name_limit;
mod profile;
#[cfg(unix)]
pub(crate) mod status;
#[cfg(unix)]
mod template;
#[cfg(unix)]
pub(crate) use adapter::ADAPTER;
#[cfg(unix)]
pub(crate) use lifecycle::{create, remove};
#[cfg(unix)]
pub(crate) use lifecycle::{start, stop};
pub(crate) use profile::PROFILE;
#[cfg(unix)]
pub(crate) use status::{daemon_forward, guest, status};
