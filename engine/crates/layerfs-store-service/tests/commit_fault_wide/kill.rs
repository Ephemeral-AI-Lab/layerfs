//! #810: the backend killed while its replies are held at the listed steps
//! (`fault_proxy::steps`, `Take::Listed`) of one wide Workspace Commit on
//! PostgreSQL (`Flight::Wide`: its reads before the lane go in batched
//! windows; `support/fault/sweep.rs` states the invariants). Needs
//! `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::fault_proxy::{Fault, Take};
use crate::fault_sweep::{sweep, Flight, Positions};

#[test]
fn the_backend_killed_at_a_wide_commit_step() {
    sweep(
        "kill_wide",
        Fault::HoldKill,
        Flight::Wide,
        Positions::Steps,
        Take::Listed,
    );
}
