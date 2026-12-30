//! #810 F5: a killed backend (the message held, the backend terminated)
//! at the server messages of a Commit whose Workspace reader opens its
//! changed base files in one batched window (`support/base_file_sweep.rs`
//! states the invariants). It takes the listed steps (`Take::Listed`).
//! Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::base_file_sweep;
use crate::fault_proxy;

#[test]
fn a_backend_killed_at_any_message_of_a_batched_base_file_commit() {
    base_file_sweep::sweep(
        "f5_kill",
        fault_proxy::Fault::HoldKill,
        base_file_sweep::Lengths::Stated,
        fault_proxy::Take::Listed,
    );
}

#[test]
fn a_backend_killed_at_any_message_of_a_commit_whose_lengths_are_not_located() {
    base_file_sweep::sweep(
        "f5_kill_cold",
        fault_proxy::Fault::HoldKill,
        base_file_sweep::Lengths::Elsewhere,
        fault_proxy::Take::Listed,
    );
}

/// The changed files are unlinked and written again: the reader resolves the
/// versions they replace in batches (#414).
#[test]
fn a_backend_killed_at_any_message_of_a_commit_that_replaces_files() {
    base_file_sweep::sweep(
        "f5_kill_replaced",
        fault_proxy::Fault::HoldKill,
        base_file_sweep::Lengths::Replaced,
        fault_proxy::Take::Listed,
    );
}
