//! #810: the backend killed while its replies are held at every step
//! (`fault_proxy::steps`, Load's turn of them) of one wide Workspace
//! Commit on PostgreSQL (`Flight::Wide`: its reads before the lane go in
//! batched windows; `support/fault/sweep.rs` states the invariants).
//! Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::fault_proxy::Fault;
use crate::fault_sweep::{sweep, Flight, Positions};

#[test]
fn the_backend_killed_at_the_edges_of_a_wide_commit() {
    sweep("kill_wide", Fault::HoldKill, Flight::Wide, Positions::Edges);
}

#[test]
#[ignore = "load: tools/run_tests.py load"]
fn the_backend_killed_at_a_wide_commit_step() {
    sweep("kill_wide", Fault::HoldKill, Flight::Wide, Positions::Turn);
}
