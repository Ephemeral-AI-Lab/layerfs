//! #768: a dropped connection at every step of one Workspace Commit's
//! server messages on PostgreSQL (`support/fault_sweep.rs` states the invariants).
//! The proxy discards message `N` and everything after it and shuts both
//! sockets of that connection. Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN
//! without it. Every quick run takes this sweep (`tools/test_selection.py`,
//! `BASIC`), with every step.
use crate::fault_proxy;
use crate::fault_sweep;

use fault_proxy::{Fault, Take};
use fault_sweep::{Flight, Positions};

#[test]
fn a_connection_dropped_at_any_message_of_a_warm_commit() {
    fault_sweep::sweep(
        "drop_warm",
        Fault::Drop,
        Flight::Warm,
        Positions::Steps,
        Take::Whole,
    );
}
