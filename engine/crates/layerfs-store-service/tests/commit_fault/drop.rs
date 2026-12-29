//! #768: a dropped connection during a Workspace Commit on PostgreSQL.
//! Default checks Commit boundaries. LAYERFS_TEST_TURN=all takes every step.
//! The proxy discards message `N` and everything after it and shuts both
//! sockets of that connection. Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN
//! without it.
use crate::fault_proxy;
use crate::fault_sweep;

use fault_proxy::Fault;
use fault_sweep::{Flight, Positions};

#[test]
fn a_connection_dropped_at_any_message_of_a_warm_commit() {
    fault_sweep::sweep("drop_warm", Fault::Drop, Flight::Warm, Positions::Cuts);
}
