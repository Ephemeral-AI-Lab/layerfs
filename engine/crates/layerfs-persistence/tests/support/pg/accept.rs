//! The accept loop of a test proxy or tap (#1314, #1316): a failed or hung
//! upstream connect fails only its own dial, and the proxy keeps accepting.
//! A tap's connects also reach the upstream in accept order.
//!
//! No PostgreSQL server is needed. The upstream is a port on this host that
//! nothing listens on, a listener whose accept queue is full, or a server
//! that answers one startup packet with one message.
use std::collections::HashSet;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::{Duration, Instant};

/// The bound on every wait here; a proxy answers a dial in milliseconds.
pub const WAIT: Duration = Duration::from_secs(5);
/// How long a connect or a read must stay unanswered to count as pending.
const PENDING: Duration = Duration::from_millis(200);
/// A startup packet with no parameters (protocol 3.0): every proxy here
/// passes it on whole.
const STARTUP: &[u8] = &[0, 0, 0, 8, 0, 3, 0, 0];
/// The server's one reply, a whole `ReadyForQuery`.
const READY: &[u8] = &[b'Z', 0, 0, 0, 5, b'I'];

/// A port on this host that nothing listens on: a connect to it is refused.
pub fn closed_port() -> SocketAddr {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

/// A listener whose accept queue is full, with the connections that fill
/// it: the kernel drops every new SYN to it, so a connect to it hangs
/// (retrying for minutes), as over a stalled path. The connect that timed
/// out shows the queue is full.
pub fn full_listener() -> (TcpListener, Vec<TcpStream>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let mut queued = Vec::new();
    loop {
        match TcpStream::connect_timeout(&address, PENDING) {
            Ok(stream) => queued.push(stream),
            Err(error) if error.kind() == ErrorKind::TimedOut => return (listener, queued),
            Err(error) => panic!("filling the accept queue: {error}"),
        }
        assert!(queued.len() < 4096, "the accept queue never filled");
    }
}

/// A dial to the proxy at `port`, its connect and reads bounded by [`WAIT`].
fn dial(port: u16, what: &str) -> TcpStream {
    let client = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), WAIT)
        .unwrap_or_else(|error| panic!("{what}: the proxy refused the dial: {error}"));
    client.set_read_timeout(Some(WAIT)).unwrap();
    client
}

/// A dial to the proxy at `port` that sends a startup packet marked `n` in
/// its last byte, which the upstream reads to tell the dials apart.
fn marked(port: u16, n: u8) -> TcpStream {
    let mut client = dial(port, &format!("dial {n}"));
    let mut startup = STARTUP.to_vec();
    startup[7] = n;
    client.write_all(&startup).unwrap();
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

/// Waits, at most [`WAIT`], until `taken` counts `count` dials.
fn taken_by(count: usize, what: &str, taken: &impl Fn() -> usize) {
    let until = Instant::now() + WAIT;
    while taken() < count {
        assert!(
            Instant::now() < until,
            "{what}: {} of {count} dials taken after {WAIT:?}",
            taken()
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// The proxy at `port` forwards to `upstream`, a [`closed_port`]: its
/// first dial ends, as with a server that cannot be reached. Then a server
/// comes up on that port, and the next dial reaches it.
pub fn a_failed_connect_ends_only_its_dial(port: u16, upstream: SocketAddr) {
    let mut first = dial(port, "the first dial");
    assert!(
        ended(&mut first),
        "the dial whose upstream connect failed ends, as with a server that cannot be reached"
    );

    let server = TcpListener::bind(upstream).unwrap();
    let served = std::thread::spawn(move || {
        let (mut stream, _) = server.accept().unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        let mut startup = [0u8; 8];
        stream.read_exact(&mut startup).unwrap();
        assert_eq!(&startup[..], STARTUP);
        stream.write_all(READY).unwrap();
    });
    let mut second = dial(port, "a dial after a failed upstream connect");
    second.write_all(STARTUP).unwrap();
    let mut reply = [0u8; 6];
    second
        .read_exact(&mut reply)
        .expect("a dial after a failed upstream connect reaches the server");
    assert_eq!(&reply[..], READY);
    served.join().unwrap();
}

/// The proxy at `port` forwards to a [`full_listener`], so each of its
/// upstream connects hangs; `taken` counts the dials it has taken. It takes
/// the first dial and then another, and after that the first is still
/// open: its connect has neither failed nor given up.
pub fn a_hung_connect_stops_no_accept(port: u16, taken: impl Fn() -> usize) {
    let mut first = dial(port, "the dial whose upstream connect hangs");
    taken_by(1, "the dial whose upstream connect hangs", &taken);
    let _other = dial(port, "another dial");
    taken_by(2, "another dial while one upstream connect hangs", &taken);
    first.set_read_timeout(Some(PENDING)).unwrap();
    assert!(
        !ended(&mut first),
        "the first dial is still open: its upstream connect still hangs"
    );
}

/// The tap at `port` forwards to `server`, a [`full_listener`] that `queued`
/// fills, and `taken` counts the dials it has taken: its connects reach the
/// server in accept order. The first dial's connect hangs; then two places
/// open in the server's queue, and the tap takes two more dials. A connect
/// that did not wait its turn would take those places at once, while the
/// kernel sends the first connect's SYN again only after a second.
pub fn connects_reach_the_upstream_in_accept_order(
    port: u16,
    server: &TcpListener,
    queued: &[TcpStream],
    taken: impl Fn() -> usize,
) {
    let filling: HashSet<SocketAddr> = queued.iter().map(|q| q.local_addr().unwrap()).collect();
    let mut dials = vec![marked(port, 0)];
    taken_by(1, "the dial whose upstream connect hangs", &taken);
    // Its SYN is sent and dropped by now. The order asserted below does not
    // depend on this wait; the wait only makes a tap that keeps no order fail.
    std::thread::sleep(PENDING);
    for _ in 0..2 {
        drop(server.accept().unwrap());
    }
    dials.push(marked(port, 1));
    dials.push(marked(port, 2));
    taken_by(3, "two more dials while the first connect hangs", &taken);

    // The server takes everything queued, in queue order (the order the
    // connects reached it), and reads the mark of each tapped one.
    server.set_nonblocking(true).unwrap();
    let until = Instant::now() + WAIT;
    let mut order = Vec::new();
    while order.len() < 3 {
        match server.accept() {
            Ok((stream, peer)) if filling.contains(&peer) => drop(stream),
            Ok((mut stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(WAIT)).unwrap();
                let mut startup = [0u8; 8];
                stream.read_exact(&mut startup).unwrap();
                order.push(startup[7]);
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                assert!(
                    Instant::now() < until,
                    "the server saw {order:?} of the 3 tapped connects after {WAIT:?}"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(error) => panic!("the server's accept: {error}"),
        }
    }
    assert_eq!(
        order,
        [0, 1, 2],
        "the server saw the tap's connects in accept order"
    );
    drop(dials);
}
