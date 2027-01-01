//! #818 lane RH: the backend killed at the listed steps
//! (`fault_proxy::steps`, `Take::Listed`) of one cold SDK read
//! (`file.stat` on a Branch with a marker present) on PostgreSQL, its
//! replies held until it is gone (`support/read_sweep_rh.rs` states the
//! invariants). Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::fault_proxy;
use crate::read_sweep_rh;

#[test]
fn a_backend_killed_at_any_message_of_a_read() {
    read_sweep_rh::sweep(
        "read_rh_kill",
        fault_proxy::Fault::HoldKill,
        fault_proxy::Take::Listed,
    );
}

/// layerfs-project#283: a read sent to a reader backend that ended while
/// idle is read again in the same call.
#[test]
fn a_read_sent_to_a_backend_ended_while_idle_is_read_again() {
    read_sweep_rh::ended_while_idle("read_rh_ended_idle");
}
