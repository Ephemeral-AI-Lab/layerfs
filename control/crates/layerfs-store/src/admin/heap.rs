//! What this process freed that glibc still holds (#1458). A machine's worker
//! serves each call on a thread of its own, and glibc keeps what those
//! threads freed. Each served call and each Store closed unused is noted
//! here; the worker's process alone starts the watcher that gives the memory
//! back once quiet (`layerfs worker`). In any other process a note only moves
//! a count.
use layerfs_os::process::Quiet;

/// The notes of this process.
pub static FREED: Quiet = Quiet::new();
