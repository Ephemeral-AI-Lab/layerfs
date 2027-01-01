//! #810: a dropped connection at the listed steps (`fault_proxy::steps`,
//! `Take::Listed`) of one wide Workspace Commit on PostgreSQL
//! (`Flight::Wide`: its reads before the lane go in batched windows;
//! `support/fault/sweep.rs` states the invariants). Needs
//! `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::fault_proxy::{Fault, Take};
use crate::fault_sweep::{sweep, Flight, Positions};

#[test]
fn a_connection_dropped_at_a_wide_commit_step() {
    sweep(
        "drop_wide",
        Fault::Drop,
        Flight::Wide,
        Positions::Steps,
        Take::Listed,
    );
}
