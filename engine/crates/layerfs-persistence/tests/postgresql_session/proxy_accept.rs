//! The fault proxy's accept loop (`support/pg/fault_proxy.rs`, issue #1314):
//! a failed or hung upstream connect fails only its own dial. The proxy keeps
//! accepting, and no other dial waits behind it.
//!
//! No PostgreSQL server is needed: the upstream is a port on this host that
//! refuses, a listener whose accept queue is full, or a plain server that
//! answers one message.
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use crate::support::pg::fault_proxy::FaultProxy;

/// The bound on every wait here; the proxy answers a dial in milliseconds.
const WAIT: Duration = Duration::from_secs(5);

/// A server URL for the proxy at `port` on this host; the proxy only parses
/// it, and nothing here speaks PostgreSQL.
fn upstream_url(port: u16) -> String {
    format!("postgresql://probe@127.0.0.1:{port}/probe?sslmode=disable")
}

/// A dial through the proxy, its reads bounded by [`WAIT`].
fn dial(proxy: &FaultProxy, what: &str) -> TcpStream {
    let client = TcpStream::connect(("127.0.0.1", proxy.port))
        .unwrap_or_else(|error| panic!("{what}: the proxy refused the dial: {error}"));
    client.set_read_timeout(Some(WAIT)).unwrap();
    client
}

/// Whether the dial's connection ended (end of stream or reset) within
/// [`WAIT`]; false when it is still open after it.
fn ended(client: &mut TcpStream) -> bool {
    let mut byte = [0u8; 1];
    match client.read(&mut byte) {
        Ok(0) => true,
        Ok(_) => panic!("no server sent anything"),
        Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => false,
        Err(_) => true,
    }
}

/// The proxy's connection slots once it holds `count` of them, or what it
/// holds after [`WAIT`].
fn slots(proxy: &FaultProxy, count: usize) -> Vec<Option<i32>> {
    let until = Instant::now() + WAIT;
    loop {
        let pids = proxy.pids();
        if pids.len() >= count || Instant::now() >= until {
            return pids;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_failed_upstream_connect_ends_only_its_own_dial() {
    // A port nothing listens on: the proxy's upstream connect is refused.
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let (proxy, _) = FaultProxy::start(&upstream_url(port));

    let mut first = dial(&proxy, "the first dial");
    assert!(
        ended(&mut first),
        "the dial whose upstream connect failed ends, as with a server that cannot be reached"
    );

    // The server comes up on that port: the next dial reaches it. It answers
    // `ping` with one whole protocol message (`ReadyForQuery`), as the proxy
    // passes the server's bytes on message by message.
    const READY: &[u8] = &[b'Z', 0, 0, 0, 5, b'I'];
    let server = TcpListener::bind(("127.0.0.1", port)).unwrap();
    std::thread::spawn(move || {
        let (mut stream, _) = server.accept().unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        let mut ping = [0u8; 4];
        stream.read_exact(&mut ping).unwrap();
        assert_eq!(&ping, b"ping");
        stream.write_all(READY).unwrap();
    });
    let mut second = dial(&proxy, "a dial after a failed upstream connect");
    second.write_all(b"ping").unwrap();
    let mut reply = [0u8; 6];
    second
        .read_exact(&mut reply)
        .expect("a dial after a failed upstream connect reaches the server");
    assert_eq!(&reply, READY);
    assert_eq!(
        proxy.pids(),
        vec![None, None],
        "each accepted dial has its slot, in accept order; neither met a PostgreSQL backend"
    );
}

#[test]
fn a_hung_upstream_connect_holds_no_other_dial() {
    // A server whose accept queue is full: the kernel drops each new SYN, so
    // a connect to it hangs (retrying for minutes), as over a stalled path.
    // The connect that timed out shows the queue is full.
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = server.local_addr().unwrap();
    let mut queued = Vec::new();
    loop {
        match TcpStream::connect_timeout(&address, Duration::from_millis(200)) {
            Ok(stream) => queued.push(stream),
            Err(error) if error.kind() == ErrorKind::TimedOut => break,
            Err(error) => panic!("filling the server's accept queue: {error}"),
        }
        assert!(
            queued.len() < 4096,
            "the server's accept queue never filled"
        );
    }
    let (proxy, _) = FaultProxy::start(&upstream_url(address.port()));

    // The proxy takes the first dial, and gives it its slot, before its
    // upstream connect, which hangs.
    let _hung = dial(&proxy, "the dial whose upstream connect hangs");
    assert_eq!(
        slots(&proxy, 1),
        vec![None],
        "the proxy took the dial whose upstream connect hangs"
    );

    // Another dial is taken, and gets the next slot, while that connect
    // still hangs: nothing frees a place in the server's queue.
    let _other = dial(&proxy, "another dial");
    let start = Instant::now();
    assert_eq!(
        slots(&proxy, 2),
        vec![None, None],
        "another dial is taken while one upstream connect hangs (waited {:?})",
        start.elapsed()
    );
    drop(queued);
}
