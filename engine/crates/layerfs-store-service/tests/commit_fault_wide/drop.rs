//! #810: a dropped connection at every step (`fault_proxy::steps`, a
//! run's turn of them) of one wide Workspace Commit on PostgreSQL
//! (`Flight::Wide`: its reads before the lane go in batched windows;
//! `support/fault/sweep.rs` states the invariants). Needs
//! `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::fault_proxy::Fault;
use crate::fault_sweep::{sweep, Flight, Positions};

#[test]
fn a_connection_dropped_at_a_wide_commit_step() {
    sweep("drop_wide", Fault::Drop, Flight::Wide, Positions::Turn);
}
