//! Authenticated control connections: the accept loop's failures, slot
//! admission, workers, bodies and retained failure records.
pub(crate) mod accept;
pub(crate) mod bodies;
pub(crate) mod retained;
pub(crate) mod slots;
pub(crate) mod workers;
