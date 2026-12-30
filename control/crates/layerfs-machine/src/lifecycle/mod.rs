//! Machine lifecycle (owner 2026-11-27): the calls that change whether a
//! machine exists or runs, one file per call, and what they share (`boot`,
//! `progress`).
#[cfg(all(feature = "machine", unix))]
pub(crate) mod boot;
#[cfg(all(feature = "machine", unix))]
pub(crate) mod create;
#[cfg(all(feature = "machine", unix))]
pub(crate) mod force_stop;
#[cfg(all(feature = "machine", unix))]
pub(crate) mod host;
#[cfg(feature = "machine")]
pub(crate) mod progress;
#[cfg(all(feature = "machine", unix))]
pub(crate) mod remove;
#[cfg(all(feature = "machine", unix))]
pub(crate) mod settle;
#[cfg(all(feature = "machine", unix))]
pub(crate) mod start;
#[cfg(all(feature = "machine", unix))]
pub(crate) mod stop;
