//! #768: the backend killed (`pg_terminate_backend`) while its replies
//! are held, the held replies delivered once it is gone, at the server
//! messages of a Workspace Commit whose head another Workspace moved
//! first, on PostgreSQL: the fused attempt (refused as a race, nothing
//! written) and the fallback on the separate path that merges and
//! publishes in the same call. Besides `support/fault_sweep.rs`'s
//! invariants, the call falls back at most once, and never when the fault
//! came at or before the race refusal reached the client. Full checks the refusal,
//! fallback and completion boundaries. Load takes its
//! turn of every step of every distinct message (`LAYERFS_TEST_TURN`),
//! five runs all of them. Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN
//! without it.
use crate::fault_proxy;
use crate::fault_sweep;

use fault_proxy::Fault;
use fault_sweep::{Flight, Positions};

#[test]
fn the_backend_killed_at_race_and_fallback_boundaries() {
    fault_sweep::sweep(
        "kill_race_edges",
        Fault::HoldKill,
        Flight::Raced,
        Positions::RaceBoundaries,
    );
}

#[test]
#[ignore = "load: tools/run_tests.py load"]
fn the_backend_killed_at_any_message_of_a_raced_commit() {
    fault_sweep::sweep(
        "kill_raced",
        Fault::HoldKill,
        Flight::Raced,
        Positions::Turn,
    );
}
