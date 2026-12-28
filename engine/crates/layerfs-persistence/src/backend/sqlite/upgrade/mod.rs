//! `store upgrade` on a SQLite Store (#804 §5.1): the format read from the
//! header alone, the frozen source of the latest schema, the chain, its checks
//! and the run.
pub(crate) mod format;
pub(crate) mod frozen;
pub(crate) mod run;
pub(crate) mod step;
pub(crate) mod verify;
