//! No PostgreSQL server needed. Keep this short deadline independent of
//! the live suite starting dozens of database connections at once.
use layerfs_persistence::{
    diagnostic::{self, Options, Outcome},
    PostgresSelection,
};
use std::{
    io::Read,
    net::TcpListener,
    time::{Duration, Instant},
};

#[test]
fn tcp_peer_that_stalls_authentication_is_bounded_and_closed() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let selection = PostgresSelection::new(
        format!("postgresql://unused@{address}/unused?sslmode=disable"),
        "layerfs",
    );
    let started = Instant::now();
    let mut observations = Vec::new();
    diagnostic::postgresql_connection(
        &selection,
        b"doctor-pg-fixture",
        Options {
            deadline: Some(started + Duration::from_millis(120)),
            ..Options::default()
        },
        &mut |_, _, _| Ok(vec![address]),
        &mut |o| observations.push(o),
    )
    .unwrap();
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(observations.iter().any(|o| o.outcome == Outcome::Unknown));
    // The kernel queues the handshake while the diagnostic waits for a reply.
    // If it timed out before connecting, fail here instead of joining a
    // thread that will be stuck in accept forever.
    listener.set_nonblocking(true).unwrap();
    let (mut socket, _) = listener
        .accept()
        .expect("diagnostic deadline expired before the TCP connection was observed");
    socket.set_nonblocking(false).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut bytes = [0u8; 1024];
    while socket
        .read(&mut bytes)
        .expect("stalled socket must close when connect future is cancelled")
        != 0
    {}
}
