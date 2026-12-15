//! The slot release's #768 fault sweeps in mount order (see
//! `release_faults` for what they check): a binary of their own,
//! `commit_abort_release_in_order`, so each stays well under the 120 s test
//! ceiling. Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::adversary;
use crate::fault_proxy;
use crate::verify768;
use crate::verify768_tap;
#[path = "../support/verify/allocation_reads.rs"]
#[allow(dead_code)]
mod verify768x;
#[path = "../support/verify/id_bookkeeping.rs"]
#[allow(dead_code)]
mod verify768y;
include!("../support/verify/release_body.rs");

#[test]
fn slot_release_lost_reply_in_order() {
    adversary::tmp();
    sweep("y_rel_drop_ord", false, Fault::Drop);
}

#[test]
fn slot_release_backend_killed_in_order() {
    adversary::tmp();
    sweep("y_rel_kill_ord", false, Fault::HoldKill);
}
