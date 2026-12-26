//! #810: a dropped connection at the server messages of a warm Workspace
//! Commit that adds families of similar files, on PostgreSQL. The proxy
//! discards message `N` and everything after it and shuts both sockets of
//! that connection. Its Save holds each family's later members until one
//! publication of the families' first members, which precedes the fused
//! message (`support/fault_sweep.rs` states the invariants). A run takes
//! its turn of every step of every distinct message
//! (`LAYERFS_TEST_TURN`), five runs all of them. Needs
//! `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::fault_proxy;
use crate::fault_sweep;

use fault_proxy::Fault;
use fault_sweep::{Flight, Positions};

#[test]
fn a_connection_dropped_at_any_message_of_a_similar_files_commit() {
    fault_sweep::sweep(
        "drop_similar",
        Fault::Drop,
        Flight::Similar,
        Positions::Turn,
    );
}
