//! The wire tap's accept loop (`support/fault/wire_tap.rs`, issue #1316): a
//! failed or hung upstream connect fails only its own dial, and the tap
//! keeps accepting.
//!
//! No PostgreSQL server is needed. The upstream is a port on this host that
//! nothing listens on, a listener whose accept queue is full, or a server
//! that answers one startup packet with one message.
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::{Duration, Instant};

use crate::verify768_tap::Tap;

/// The bound on every wait here; the tap answers a dial in milliseconds.
const WAIT: Duration = Duration::from_secs(5);
/// How long a connect or a read must stay unanswered to count as pending.
const PENDING: Duration = Duration::from_millis(200);
/// A startup packet with no parameters (protocol 3.0), and the server's one
/// reply, a whole `ReadyForQuery`.
const STARTUP: &[u8] = &[0, 0, 0, 8, 0, 3, 0, 0];
const READY: &[u8] = &[b'Z', 0, 0, 0, 5, b'I'];

/// A dial to the tap, its connect and reads bounded by [`WAIT`].
fn dial(tap: &Tap, what: &str) -> TcpStream {
    let client = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], tap.port)), WAIT)
        .unwrap_or_else(|error| panic!("{what}: the tap refused the dial: {error}"));
    client.set_read_timeout(Some(WAIT)).unwrap();
    client
}

/// Whether the dial's connection ended (end of stream or reset) within its
/// read timeout; false when it is still open after it.
fn ended(client: &mut TcpStream) -> bool {
    let mut byte = [0u8; 1];
    match client.read(&mut byte) {
        Ok(0) => true,
        Ok(_) => panic!("no server sent anything"),
        Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => false,
        Err(_) => true,
    }
}

/// Waits, at most [`WAIT`], until the tap has given `count` dials an index.
fn taken_by(tap: &Tap, count: usize, what: &str) {
    let until = Instant::now() + WAIT;
    while tap.disarm().len() < count {
        assert!(
            Instant::now() < until,
            "{what}: {} of {count} dials taken after {WAIT:?}",
            tap.disarm().len()
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_failed_upstream_connect_ends_only_its_own_dial() {
    // A port nothing listens on: the tap's upstream connect is refused.
    let upstream = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let tap = Tap::start(upstream);
    let mut first = dial(&tap, "the first dial");
    assert!(
        ended(&mut first),
        "the dial whose upstream connect failed ends, as with a server that cannot be reached"
    );

    // The server comes up on that port: the next dial reaches it.
    let server = TcpListener::bind(upstream).unwrap();
    let served = std::thread::spawn(move || {
        let (mut stream, _) = server.accept().unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        let mut startup = [0u8; 8];
        stream.read_exact(&mut startup).unwrap();
        assert_eq!(&startup[..], STARTUP);
        stream.write_all(READY).unwrap();
    });
    let mut second = dial(&tap, "a dial after a failed upstream connect");
    second.write_all(STARTUP).unwrap();
    let mut reply = [0u8; 6];
    second
        .read_exact(&mut reply)
        .expect("a dial after a failed upstream connect reaches the server");
    assert_eq!(&reply[..], READY);
    served.join().unwrap();
    assert_eq!(
        tap.disarm().len(),
        2,
        "each accepted dial has its index, in accept order"
    );
}

#[test]
fn a_hung_upstream_connect_stops_no_accept() {
    // A server whose accept queue is full: the kernel drops each new SYN, so
    // a connect to it hangs (retrying for minutes), as over a stalled path.
    // The connect that timed out shows the queue is full.
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = server.local_addr().unwrap();
    let mut queued = Vec::new();
    loop {
        match TcpStream::connect_timeout(&address, PENDING) {
            Ok(stream) => queued.push(stream),
            Err(error) if error.kind() == ErrorKind::TimedOut => break,
            Err(error) => panic!("filling the server's accept queue: {error}"),
        }
        assert!(
            queued.len() < 4096,
            "the server's accept queue never filled"
        );
    }
    let tap = Tap::start(address);

    // The tap takes the first dial, whose upstream connect hangs, and then
    // another; the first is still open after that.
    let mut first = dial(&tap, "the dial whose upstream connect hangs");
    taken_by(&tap, 1, "the dial whose upstream connect hangs");
    let _other = dial(&tap, "another dial");
    taken_by(&tap, 2, "another dial while one upstream connect hangs");
    first.set_read_timeout(Some(PENDING)).unwrap();
    assert!(
        !ended(&mut first),
        "the first dial is still open: its upstream connect still hangs"
    );
    drop((server, queued));
}
