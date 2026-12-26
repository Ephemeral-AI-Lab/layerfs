//! The bound on the connections one export serves at once
//! (`CONNECTIONS_HELD`): one more is closed at once, the others are served
//! on, a closed one frees its slot, and a full export stops promptly.
use crate::client::{Client, MOUNT};
use crate::rig::Rig;
use layerfs_nfs::{
    protocol::{
        rpc::{write_record, Records},
        xdr::Writer,
    },
    Server, CONNECTIONS_HELD,
};
use std::{
    fs, io,
    net::{SocketAddr, TcpListener, TcpStream},
    path::PathBuf,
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

#[test]
fn a_connection_over_the_bound_is_closed_and_a_closed_one_frees_its_slot() {
    let (base, rig, server) = serving("bound");
    let address = server.local_addr();
    let mut first = Client::connect(address, UID, GID);
    let root = first.mnt("/");
    let mut held: Vec<_> = (1..CONNECTIONS_HELD)
        .map(|_| TcpStream::connect(address).unwrap())
        .collect();
    refused(address);
    refused(address);
    first.getattr(&root).unwrap();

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
fn an_export_with_every_connection_taken_stops_promptly() {
    let (base, rig, server) = serving("stop");
    let address = server.local_addr();
    let held: Vec<_> = (0..CONNECTIONS_HELD)
        .map(|_| TcpStream::connect(address).unwrap())
        .collect();
    refused(address);
    let started = Instant::now();
    stopped(base, rig, server);
    assert!(started.elapsed() < WAIT, "{:?}", started.elapsed());
    drop(held);
}
