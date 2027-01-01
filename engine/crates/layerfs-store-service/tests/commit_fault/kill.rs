//! #768: the backend killed (`pg_terminate_backend`) at the server
//! messages of one Workspace Commit on PostgreSQL while its replies are
//! held (`support/fault_sweep.rs` states the invariants). The held
//! replies and the server's last words are delivered once the backend is
//! gone. It takes the listed steps (`Take::Listed`). Needs
//! `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::fault_proxy;
use crate::fault_sweep;

use fault_proxy::{Fault, Take};
use fault_sweep::{Flight, Positions};

#[test]
fn the_backend_killed_at_any_message_of_a_warm_commit() {
    fault_sweep::sweep(
        "kill_warm",
        Fault::HoldKill,
        Flight::Warm,
        Positions::Steps,
        Take::Listed,
    );
}
