//! Independent #768 check (not the author's tests): a lost reply or a killed
//! backend on the release write a closing Workspace sends when it finds the
//! Store's idle slot taken (`Producer::hand_to`, the conditional rewind
//! `UPDATE ... WHERE next_ordinal = first + count`), on PostgreSQL.
//!
//! Two Workspaces on one service commit one file each (the second handle's
//! block is reserved after the first's). The first unmount takes the idle
//! slot; the second finds it taken, and the handle whose kept ordinals end
//! later (the second Commit's) is released: in `reverse` order that is the
//! slot's handle, in mount order the closing one. A pass-through tap names
//! the SQL of every server message, so the release transaction (the one
//! whose requests run the publication statement) is found in a clean
//! flight, and every one of its messages is then faulted, `Drop` and
//! `HoldKill`, in both orders.
//!
//! After each faulted unmount, checked:
//! * the Store's counter is either unmoved or rewound by exactly the
//!   released handle's kept ordinals, never below a stored value;
//! * the faulted service never moves the counter again (no second release,
//!   none at its close), and a Commit on it is never answered `Committed`
//!   with a duplicate; its answer is reported;
//! * after the faulted service is gone, every id below the counter that no
//!   row uses stays unused for good: a fresh service's Commits on both
//!   Branches and a new one land, and no id lost at that point is used
//!   (`support/verify768y.rs`); trees read back;
//! * at the end: no backend in a transaction, amcheck, no duplicated
//!   allocation.
//!
//! Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
//!
//! Split into two binaries so each stays well under the 120 s test ceiling:
//! `commit_abort_release` (this module: the reverse-order sweeps and the
//! held release) and `commit_abort_release_in_order`
//! (`release_faults_in_order`). Both include the shared body
//! (`support/verify/release_body.rs`).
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
fn slot_release_lost_reply_reverse() {
    adversary::tmp();
    sweep("y_rel_drop_rev", true, Fault::Drop);
}

#[test]
fn slot_release_backend_killed_reverse() {
    adversary::tmp();
    sweep("y_rel_kill_rev", true, Fault::HoldKill);
}

/// The release write held (proxy `Pause`) after its transaction began and
/// before it takes the lane, while another service on the Store reserves
/// and commits past the released handle's kept ordinals. The conditional
/// rewind must then not apply (the counter no longer ends them): the other
/// service's kept block stays above the counter, and its next Commit and a
/// fresh service's Commit never overlap anything. Both orders.
#[test]
fn slot_release_held_while_another_service_reserves() {
    adversary::tmp();
    for reverse in [true, false] {
        let Some(rig) = rig(&format!("y_rel_pause_{reverse}")) else {
            return;
        };
        let store = &rig.store;
        let mut lost = Lost::default();
        lost.closed_point(store, "init");
        let b0 = store.fork("p0");
        let b1 = store.fork("p1");
        let b2 = store.fork("p2");
        let selection = store.with_lock_timeout(&store.selection_via(&rig.url), 5_000);
        let service = Service::open(store, selection);
        let w0 = service.bind(b0);
        let w1 = service.bind(b1);
        write(&w0, "/zero", b"zero\n");
        committed(&w0, "w0");
        write(&w1, "/one", b"one\n");
        committed(&w1, "w1");
        let (first, second) = if reverse { (w1, w0) } else { (w0, w1) };
        service.unmount(first);
        let before = alloc(store);
        // Message 7 is the reply that ends the release transaction's BEGIN
        // batch (the clean flight of the sweeps above): the lane is not
        // taken yet.
        rig.proxy.arm(Some((7, Fault::Pause)));
        let held = std::thread::scope(|scope| {
            let unmount = scope.spawn(|| service.try_unmount(second));
            assert!(rig.proxy.wait_fired(std::time::Duration::from_secs(10)));
            // Another service reserves and commits while the release waits.
            let other = store.open();
            let w2 = other.bind(b2);
            for k in 0..40 {
                write(
                    &w2,
                    &format!("/other{k}"),
                    format!("other {k}\n").as_bytes(),
                );
            }
            committed(&w2, "the other service");
            let mid = alloc(store);
            rig.proxy.release();
            let result = unmount.join().unwrap();
            (result, other, w2, mid)
        });
        let window = rig.proxy.disarm();
        let (result, other, w2, mid) = held;
        let after = alloc(store);
        println!(
            "Y_RELEASE_PAUSE {{\"reverse\":{reverse},\"fired\":{},\"unmount\":\"{}\",\"before\":\"{before:?}\",\"mid\":\"{mid:?}\",\"after\":\"{after:?}\"}}",
            window.fired.is_some(),
            format!("{result:?}").replace('"', "'")
        );
        assert!(result.is_ok(), "reverse={reverse}: {result:?}");
        assert!(
            mid.next_ordinal > before.next_ordinal,
            "the other service reserved past the kept ordinals: {before:?} {mid:?}"
        );
        assert_eq!(
            after.next_ordinal, mid.next_ordinal,
            "reverse={reverse}: the rewind applied after another reservation"
        );
        lost.check(store, "after the held release");
        // The other service's handle keeps its block above; it commits on.
        write(&w2, "/again", b"again\n");
        committed(&w2, "the other service again");
        other.unmount(w2);
        other.service.close().unwrap();
        other.owner.stop().unwrap();
        service.service.close().unwrap();
        service.owner.stop().unwrap();
        lost.closed_point(store, "both closed");
        let fresh = store.open();
        let w = fresh.bind(b0);
        write(&w, "/fresh", b"fresh\n");
        committed(&w, "fresh");
        fresh.unmount(w);
        fresh.service.close().unwrap();
        fresh.owner.stop().unwrap();
        lost.closed_point(store, "fresh closed");
        assert!(store.tree(b2).contains_key("/again"));
        let duplicates = verify768::duplicate_allocations(store);
        assert!(duplicates.is_empty(), "{duplicates:#?}");
    }
}
