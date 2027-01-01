//! Writer admission and the publication lane.
pub(crate) mod exclusion;
pub(crate) mod lifetime;
#[allow(clippy::module_inception)]
pub(crate) mod publication;
pub(crate) mod writer_admission;
