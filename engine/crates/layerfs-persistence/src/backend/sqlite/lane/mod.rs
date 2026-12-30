//! Writer admission and the publication lane.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod exclusion;
#[allow(clippy::module_inception)]
pub(crate) mod publication;
pub(crate) mod writer_admission;
