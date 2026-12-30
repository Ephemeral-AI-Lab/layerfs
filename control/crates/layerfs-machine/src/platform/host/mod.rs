//! `host`: Sandboxes on the host's own OS (not the host itself).
#[cfg(unix)]
mod adapter;
#[cfg(unix)]
pub(crate) mod lifecycle;
mod profile;
#[cfg(unix)]
pub(crate) mod status;
#[cfg(unix)]
pub(crate) use adapter::ADAPTER;
#[cfg(unix)]
pub(crate) use lifecycle::start;
pub(crate) use profile::PROFILE;
#[cfg(unix)]
pub(crate) use status::status;
