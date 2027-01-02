//! The bound on the connections one export serves at once
//! (`CONNECTIONS_HELD`): with all of them taken, a new one takes the place of
//! the oldest that has named neither the export's path nor a handle of it,
//! and is closed when every one has. A closed one frees its slot, and a full
//! export stops promptly.
use crate::client::{Client, BADHANDLE, MOUNT, NFS, NOENT};
use crate::rig::Rig;
use layerfs_nfs::{
    protocol::{
        rpc::{write_record, Records},
        xdr::Writer,
    },
    Server, CONNECTIONS_HELD,
};
use std::{
    collections::VecDeque,
    fs, io,
    net::{SocketAddr, TcpListener, TcpStream},
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

const UID: u32 = 501;
const GID: u32 = 20;
/// The longest any one step here may wait.
const WAIT: Duration = Duration::from_secs(10);

fn serving(label: &str) -> (PathBuf, Rig, Server) {
    let base = std::env::temp_dir().join(format!("layerfs-nfs-n{}-{label}", std::process::id()));
    drop(fs::remove_dir_all(&base));
    let tree = base.join("tree");
    fs::create_dir_all(&tree).unwrap();
    fs::write(tree.join("README.md"), b"# fixture\n").unwrap();
    let rig = Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    let server = rig.serve(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID);
    (base, rig, server)
}
fn stopped(base: PathBuf, rig: Rig, server: Server) {
    let released = server.stop();
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}
/// The answer to one MOUNT NULL call on a connection of its own; `None` when
/// the export closed the connection instead.
fn answer(address: SocketAddr) -> io::Result<Option<Vec<u8>>> {
    let mut call = Writer::new();
    call.u32(7).u32(0).u32(2).u32(MOUNT).u32(3).u32(0);
    // AUTH_NONE, as credential and as verifier.
    call.u32(0).u32(0).u32(0).u32(0);
    let mut stream = TcpStream::connect(address)?;
    drop(stream.set_read_timeout(Some(WAIT)));
    write_record(&mut stream, call.as_bytes())?;
    Records::new().read(&mut stream)
}
/// The export closes a new connection without an answer.
fn refused(address: SocketAddr) {
    use io::ErrorKind::{TimedOut, WouldBlock};
    match answer(address) {
        Ok(None) => {}
        Err(error) if !matches!(error.kind(), TimedOut | WouldBlock) => {}
        other => panic!("a connection over the bound: {other:?}"),
    }
}

/// Whether the export has closed `stream`, on which it owes no answer.
fn closed(stream: &mut TcpStream) -> bool {
    use io::ErrorKind::{TimedOut, WouldBlock};
    stream
        .set_read_timeout(Some(Duration::from_millis(1)))
        .unwrap();
    match io::Read::read(stream, &mut [0; 1]) {
        Ok(read) => read == 0,
        Err(error) => !matches!(error.kind(), TimedOut | WouldBlock),
    }
}

#[test]
fn connections_that_say_nothing_give_way_to_a_client() {
    let (base, rig, server) = serving("silent");
    let address = server.local_addr();
    let mut silent: Vec<_> = (0..CONNECTIONS_HELD)
        .map(|_| TcpStream::connect(address).unwrap())
        .collect();
    let mut client = Client::connect(address, UID, GID);
    let root = client.mnt("/");
    client.getattr(&root).unwrap();
    // the oldest made room, no other
    assert!(closed(&mut silent[0]));
    assert!(!silent[1..].iter_mut().any(closed));

    // more of them take each other's places, never the client's
    let more: Vec<_> = (0..3 * CONNECTIONS_HELD)
        .map(|_| TcpStream::connect(address).unwrap())
        .collect();
    client.getattr(&root).unwrap();
    let mut second = Client::connect(address, UID, GID);
    second.getattr(&root).unwrap();
    client.getattr(&root).unwrap();
    drop((client, second, silent, more));
    stopped(base, rig, server);
}

#[test]
fn calls_that_do_not_name_the_export_keep_no_place() {
    let (base, rig, server) = serving("unnamed");
    let address = server.local_addr();
    let mut first = Client::connect(address, UID, GID);
    let root = first.mnt("/");
    let mut forged = root.clone();
    *forged.last_mut().unwrap() ^= 1;
    let mut others: Vec<_> = (1..CONNECTIONS_HELD)
        .map(|_| Client::connect(address, UID, GID))
        .collect();
    for (at, other) in others.iter_mut().enumerate() {
        match at % 4 {
            0 => assert_eq!(other.try_mnt("/other"), Err(NOENT)),
            1 => assert_eq!(other.getattr(&forged).unwrap_err(), BADHANDLE),
            2 => assert_eq!(other.call(MOUNT, 5, &[]).0, 0),
            _ => assert_eq!(other.call(NFS, 0, &[]).0, 0),
        }
    }
    let mut clients: Vec<_> = (1..CONNECTIONS_HELD)
        .map(|_| {
            let mut client = Client::connect(address, UID, GID);
            client.getattr(&root).unwrap();
            client
        })
        .collect();
    for client in &mut clients {
        client.getattr(&root).unwrap();
    }
    first.getattr(&root).unwrap();
    drop((first, others, clients));
    stopped(base, rig, server);
}

#[test]
fn connections_that_named_the_export_are_kept_and_a_closed_one_frees_its_slot() {
    let (base, rig, server) = serving("bound");
    let address = server.local_addr();
    let mut first = Client::connect(address, UID, GID);
    let root = first.mnt("/");
    let mut path = Writer::new();
    path.opaque(b"/");
    let path = path.into_bytes();
    let mut held: Vec<_> = (1..CONNECTIONS_HELD)
        .map(|at| {
            let mut client = Client::connect(address, UID, GID);
            // by the path (MNT, UMNT), or by a handle alone, as after a
            // reconnect
            match at % 3 {
                0 => assert_eq!(client.mnt("/"), root),
                1 => assert_eq!(client.call(MOUNT, 3, &path).0, 0),
                _ => drop(client.getattr(&root).unwrap()),
            }
            client
        })
        .collect();
    refused(address);
    refused(address);
    for client in held.iter_mut().chain([&mut first]) {
        client.getattr(&root).unwrap();
    }

    // The export sees the end of a connection a moment after its client
    // closed it.
    drop(held.pop());
    let deadline = Instant::now() + WAIT;
    while !matches!(answer(address), Ok(Some(_))) {
        assert!(Instant::now() < deadline, "the slot is free again");
        std::thread::sleep(Duration::from_millis(10));
    }
    first.getattr(&root).unwrap();
    drop((first, held));
    stopped(base, rig, server);
}

#[test]
fn a_client_is_served_on_while_others_keep_connecting() {
    let (base, rig, server) = serving("storm");
    let address = server.local_addr();
    let mut client = Client::connect(address, UID, GID);
    let root = client.mnt("/");
    let mut silent: Vec<_> = (1..CONNECTIONS_HELD)
        .map(|_| TcpStream::connect(address).unwrap())
        .collect();
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        for _ in 0..3 {
            scope.spawn(|| {
                // More of them open at once than the export serves.
                let mut open = VecDeque::new();
                while !done.load(Ordering::Relaxed) {
                    open.extend(TcpStream::connect(address));
                    if open.len() > CONNECTIONS_HELD {
                        open.pop_front();
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            });
        }
        // Until the first ones have all given way, and then some.
        let served = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let deadline = Instant::now() + WAIT;
            while !silent.iter_mut().all(closed) {
                assert!(Instant::now() < deadline, "the silent ones give way");
                client.getattr(&root).unwrap();
            }
            for _ in 0..500 {
                client.getattr(&root).unwrap();
            }
        }));
        done.store(true, Ordering::Relaxed);
        served.unwrap();
    });
    drop(client);
    stopped(base, rig, server);
}

#[test]
fn named_connections_sending_empty_non_final_fragments_close_and_free_their_slots() {
    let (base, rig, server) = serving("empty-fragment");
    let address = server.local_addr();
    let mut first = Client::connect(address, UID, GID);
    let root = first.mnt("/");

    let mut mnt = Writer::new();
    mnt.u32(7).u32(0).u32(2).u32(MOUNT).u32(3).u32(1);
    mnt.u32(0).u32(0).u32(0).u32(0);
    mnt.opaque(b"/");
    let mnt = mnt.into_bytes();

    let mut bad: Vec<_> = (1..CONNECTIONS_HELD)
        .map(|_| {
            let mut stream = TcpStream::connect(address).unwrap();
            stream.set_read_timeout(Some(WAIT)).unwrap();
            write_record(&mut stream, &mnt).unwrap();
            assert!(Records::new().read(&mut stream).unwrap().is_some());
            stream
        })
        .collect();
    refused(address);

    // Keep the peer sockets open while sending zero-length non-final fragments
    // (both at the start of a chain and after a non-empty fragment): the export
    // must drop those connections itself and release their CONNECTIONS_HELD slots.
    for (at, stream) in bad.iter_mut().enumerate() {
        let poison: &[u8] = if at % 2 == 0 {
            &[0; 8]
        } else {
            &[0, 0, 0, 4, b'a', b'b', b'c', b'd', 0, 0, 0, 0]
        };
        io::Write::write_all(stream, poison).unwrap();
    }

    let deadline = Instant::now() + Duration::from_secs(2);
    while !bad.iter_mut().all(closed) || !matches!(answer(address), Ok(Some(_))) {
        assert!(
            Instant::now() < deadline,
            "empty non-final fragments close their named connections and free slots"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(server.fenced().is_none());
    first.getattr(&root).unwrap();
    let mut next = Client::connect(address, UID, GID);
    assert_eq!(next.mnt("/"), root);
    drop((first, next, bad));
    stopped(base, rig, server);
}

#[test]
fn an_export_with_every_connection_taken_stops_promptly() {
    for named in [false, true] {
        let (base, rig, server) = serving(if named { "stop-named" } else { "stop" });
        let address = server.local_addr();
        let mut held: Vec<_> = (0..CONNECTIONS_HELD)
            .map(|_| Client::connect(address, UID, GID))
            .collect();
        if named {
            for client in &mut held {
                client.mnt("/");
            }
        }
        let started = Instant::now();
        stopped(base, rig, server);
        assert!(started.elapsed() < WAIT, "{:?}", started.elapsed());
        drop(held);
    }
}
