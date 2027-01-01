//! #818 lane RH (H4): the backend killed at the listed steps
//! (`fault_proxy::steps`, `Take::Listed`) of one cold `file.blame` whose
//! walk reads first-parent windows (`lineage_chain_window`) on PostgreSQL,
//! its replies held until it is gone (`support/read_sweep_rh.rs` states
//! the invariants). Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::fault_proxy;
use crate::read_sweep_rh;

#[test]
fn a_backend_killed_at_any_message_of_a_blame() {
    read_sweep_rh::sweep_blame(
        "history_rh_kill",
        fault_proxy::Fault::HoldKill,
        fault_proxy::Take::Listed,
    );
}
