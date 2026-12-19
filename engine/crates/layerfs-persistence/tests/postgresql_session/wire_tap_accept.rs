//! The wire tap's accept loop (`support/pg/wire_tap.rs`, issue #1316); no
//! PostgreSQL server is needed.
use crate::support::pg::accept;
use crate::support::pg::wire_tap::Tap;

#[test]
fn a_failed_upstream_connect_ends_only_its_own_dial() {
    let upstream = accept::closed_port();
    let tap = Tap::start(upstream);
    accept::a_failed_connect_ends_only_its_dial(tap.port, upstream);
    assert_eq!(
        tap.disarm().len(),
        2,
        "each accepted dial has its index, in accept order"
    );
}

#[test]
fn a_hung_upstream_connect_stops_no_accept() {
    let (server, queued) = accept::full_listener();
    let tap = Tap::start(server.local_addr().unwrap());
    accept::a_hung_connect_stops_no_accept(tap.port, || tap.disarm().len());
    drop((server, queued));
}

#[test]
fn the_upstream_sees_the_connects_in_accept_order() {
    let (server, queued) = accept::full_listener();
    let tap = Tap::start(server.local_addr().unwrap());
    accept::connects_reach_the_upstream_in_accept_order(tap.port, &server, &queued, || {
        tap.disarm().len()
    });
    drop((server, queued));
}
