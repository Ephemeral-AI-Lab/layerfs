//! The fault proxy's accept loop (`support/pg/fault_proxy.rs`, issue #1314);
//! no PostgreSQL server is needed.
use std::net::SocketAddr;

use crate::support::pg::accept;
use crate::support::pg::fault_proxy::FaultProxy;

/// A proxy to `upstream`. It only parses the URL; nothing here speaks
/// PostgreSQL.
fn proxy_to(upstream: SocketAddr) -> FaultProxy {
    let url = format!("postgresql://probe@{upstream}/probe?sslmode=disable");
    FaultProxy::start(&url).0
}

#[test]
fn a_failed_upstream_connect_ends_only_its_own_dial() {
    let upstream = accept::closed_port();
    let proxy = proxy_to(upstream);
    accept::a_failed_connect_ends_only_its_dial(proxy.port, upstream);
    assert_eq!(
        proxy.pids(),
        vec![None, None],
        "each accepted dial has its slot, in accept order; neither met a PostgreSQL backend"
    );
}

#[test]
fn a_hung_upstream_connect_holds_no_other_dial() {
    let (server, queued) = accept::full_listener();
    let proxy = proxy_to(server.local_addr().unwrap());
    accept::a_hung_connect_stops_no_accept(proxy.port, || proxy.pids().len());
    drop((server, queued));
}
