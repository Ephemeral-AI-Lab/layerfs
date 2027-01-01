//! #818 lane RH: a connection dropped at the listed steps
//! (`fault_proxy::steps`, `Take::Listed`) of one cold SDK read
//! (`file.stat` on a Branch with a marker present) on PostgreSQL
//! (`support/read_sweep_rh.rs` states the invariants). Needs
//! `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::fault_proxy;
use crate::read_sweep_rh;

#[test]
fn a_connection_dropped_at_any_message_of_a_read() {
    read_sweep_rh::sweep(
        "read_rh_drop",
        fault_proxy::Fault::Drop,
        fault_proxy::Take::Listed,
    );
}
