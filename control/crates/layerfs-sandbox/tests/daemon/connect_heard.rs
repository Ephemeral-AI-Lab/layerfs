//! What a failed connect to a recorded daemon endpoint says (one-root
//! §3.4a, review B1): only a refused connection, nothing listening, is
//! gone; every other error is no definitive answer, busy, since a gone
//! daemon's Workspaces are closed and their overlays deleted.
use layerfs_sandbox::route::daemon::channel::pool::{connect_heard, Heard};
use std::io::{Error, ErrorKind};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

#[test]
fn only_a_refused_connection_is_gone() {
    assert!(matches!(
        connect_heard(&Error::from(ErrorKind::ConnectionRefused)),
        Heard::Gone(_)
    ));
    for kind in [
        ErrorKind::AddrNotAvailable,
        ErrorKind::HostUnreachable,
        ErrorKind::NetworkUnreachable,
        ErrorKind::NotFound,
        ErrorKind::TimedOut,
        ErrorKind::WouldBlock,
        ErrorKind::ConnectionReset,
        ErrorKind::PermissionDenied,
        ErrorKind::Other,
    ] {
        let heard = connect_heard(&Error::from(kind));
        assert!(matches!(heard, Heard::Busy(_)), "{kind:?}: {heard:?}");
    }
}

/// A real connect to a loopback port nothing listens on is refused, and
/// so gone, with what was observed.
#[test]
fn a_closed_loopback_port_is_gone() {
    let closed = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let error = TcpStream::connect_timeout(&closed, Duration::from_secs(2)).unwrap_err();
    match connect_heard(&error) {
        Heard::Gone(why) => assert!(why.contains("nothing listens"), "{why}"),
        heard => panic!("{error:?}: {heard:?}"),
    }
}
