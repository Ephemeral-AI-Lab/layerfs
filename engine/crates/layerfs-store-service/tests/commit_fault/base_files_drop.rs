//! #810 F5: a dropped connection at the server messages of a Commit whose
//! Workspace reader opens its changed base files in one batched window
//! (`support/base_file_sweep.rs` states the invariants). Each test says
//! which steps it takes (`Take`). Needs `LAYERFS_TEST_POSTGRES_URL`;
//! NOT_RUN without it.
use crate::base_file_sweep;
use crate::fault_proxy;

#[test]
fn a_connection_dropped_at_any_message_of_a_batched_base_file_commit() {
    base_file_sweep::sweep(
        "f5_drop",
        fault_proxy::Fault::Drop,
        base_file_sweep::Lengths::Stated,
        fault_proxy::Take::Whole,
    );
}

#[test]
fn a_connection_dropped_at_any_message_of_a_commit_whose_lengths_are_not_located() {
    base_file_sweep::sweep(
        "f5_drop_cold",
        fault_proxy::Fault::Drop,
        base_file_sweep::Lengths::Elsewhere,
        fault_proxy::Take::Listed,
    );
}

/// The changed files are unlinked and written again: the reader resolves the
/// versions they replace in batches (#414).
#[test]
fn a_connection_dropped_at_any_step_of_a_commit_that_replaces_files() {
    base_file_sweep::sweep(
        "f5_drop_replaced",
        fault_proxy::Fault::Drop,
        base_file_sweep::Lengths::Replaced,
        fault_proxy::Take::Listed,
    );
}
