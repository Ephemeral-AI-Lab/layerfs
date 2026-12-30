//! #768: a dropped connection at the server messages of a Workspace's
//! first Commit on a newly opened Store service on PostgreSQL: the cold
//! flight, with the id block reservation, the statement prepares and the
//! lane connection's connect. The proxy discards message `N` and
//! everything after it and shuts both sockets of that connection
//! (`support/fault_sweep.rs` states the invariants). It takes the listed
//! steps (`Take::Listed`). Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN
//! without it.
use crate::fault_proxy;
use crate::fault_sweep;

use fault_proxy::{Fault, Take};
use fault_sweep::{Flight, Positions};

#[test]
fn a_connection_dropped_at_any_message_of_a_first_commit() {
    fault_sweep::sweep(
        "drop_first",
        Fault::Drop,
        Flight::First,
        Positions::Steps,
        Take::Listed,
    );
}
