//! #810 F5: a killed backend (the message held, the backend terminated) at every server
//! message of a Commit whose Workspace reader opens its changed base files
//! in one batched window (`support/base_file_sweep.rs` states the
//! invariants). Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::base_file_sweep;
use crate::fault_proxy;

#[test]
fn a_backend_killed_at_any_message_of_a_batched_base_file_commit() {
    base_file_sweep::sweep(
        "f5_kill",
        fault_proxy::Fault::HoldKill,
        base_file_sweep::Lengths::Stated,
    );
}

#[test]
fn a_backend_killed_at_any_message_of_a_commit_whose_lengths_are_not_located() {
    base_file_sweep::sweep(
        "f5_kill_cold",
        fault_proxy::Fault::HoldKill,
        base_file_sweep::Lengths::Elsewhere,
    );
}

/// The changed files are unlinked and written again: the reader resolves the
/// versions they replace in batches (#414). The parts take every third
/// message each, so that each ends in about a minute.
fn replaced(part: u64) {
    base_file_sweep::sweep_part(
        &format!("f5_kill_replaced_{part}"),
        fault_proxy::Fault::HoldKill,
        base_file_sweep::Lengths::Replaced,
        (part, 3),
    );
}

#[test]
fn a_backend_killed_at_any_message_of_a_commit_that_replaces_files_1_of_3() {
    replaced(0);
}

#[test]
fn a_backend_killed_at_any_message_of_a_commit_that_replaces_files_2_of_3() {
    replaced(1);
}

#[test]
fn a_backend_killed_at_any_message_of_a_commit_that_replaces_files_3_of_3() {
    replaced(2);
}
