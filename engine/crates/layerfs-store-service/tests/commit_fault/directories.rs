//! #810 F3: a dropped connection, and the backend killed while its
//! replies are held, at the server messages of a warm Workspace Commit
//! whose change touches two base directories nothing read before (`/one`,
//! `/two`), so their delta-encoded root pages are one grouped read
//! (see `support/fault/sweep.rs`). Default checks the boundaries. For drops,
//! LAYERFS_TEST_TURN=all takes every step. For kills, Load takes its turn
//! of every step of every distinct message (`LAYERFS_TEST_TURN`), five
//! runs all of them. Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without
//! it.
use crate::fault_proxy;
use crate::fault_sweep;

use fault_proxy::Fault;
use fault_sweep::{Flight, Positions};

#[test]
fn a_connection_dropped_at_any_message_of_a_spread_commit() {
    fault_sweep::sweep("drop_spread", Fault::Drop, Flight::Spread, Positions::Cuts);
}

#[test]
fn the_backend_killed_at_the_edges_of_a_spread_commit() {
    fault_sweep::sweep(
        "kill_spread",
        Fault::HoldKill,
        Flight::Spread,
        Positions::Edges,
    );
}

#[test]
#[ignore = "load: tools/run_tests.py load"]
fn the_backend_killed_at_any_message_of_a_spread_commit() {
    fault_sweep::sweep(
        "kill_spread",
        Fault::HoldKill,
        Flight::Spread,
        Positions::Turn,
    );
}
