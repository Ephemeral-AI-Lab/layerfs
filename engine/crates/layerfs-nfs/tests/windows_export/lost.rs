//! A lost endpoint accepts only the old UMNT followed by UMNTALL.
use super::client::{Client, MOUNT, NFS};
use layerfs_nfs::{protocol::xdr::Writer, LostUnc};
use std::{
    io::{self, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

// Deliberately synthetic names and child processes. No mount or Store.
const HOST: &str = "127.0.219.92";
const ROOT: &str = r"\\127.0.219.92\65be8dc6e9654ba7918ef60d0c95e035";
const EXPORT: &[u8] = b"/65be8dc6e9654ba7918ef60d0c95e035";

#[test]
fn a_retired_socket_must_already_belong_to_this_offer() {
    let wrong = TcpListener::bind(("127.0.219.93", 0)).unwrap();
    assert!(matches!(
        LostUnc::on_retired_socket(wrong, Path::new(ROOT)),
        Err(e) if e.kind() == io::ErrorKind::InvalidInput
    ));
    let socket = TcpListener::bind((HOST, 0)).unwrap();
    let addr = socket.local_addr().unwrap();
    let observer = LostUnc::on_retired_socket(socket, Path::new(ROOT)).unwrap();
    let mut client = Client::connect(addr, 10, 10);
    let mut path = Writer::new();
    path.opaque(EXPORT);
    assert_eq!(client.call(NFS, 14, &[]).0, 1);
    assert_eq!(client.call(MOUNT, 1, path.as_bytes()).0, 3);
    assert_eq!(client.call(MOUNT, 4, &[]).0, 3);
    assert_eq!(client.call(MOUNT, 3, path.as_bytes()), (0, Vec::new()));
    assert_eq!(client.call(MOUNT, 4, &[]), (0, Vec::new()));
    drop(client);
    observer.wait().unwrap();
    TcpListener::bind(addr).unwrap();
}

fn exit(success: bool) -> Child {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .arg(if success {
            "--help"
        } else {
            "--invalid-test-flag"
        })
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() >= Duration::from_secs(4) {
            let _ = child.kill();
            child.wait().unwrap();
            panic!("fixture child did not exit");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(child.wait().unwrap().success(), success);
    child
}

fn local() -> SocketAddr {
    TcpListener::bind((HOST, 0)).unwrap().local_addr().unwrap()
}

#[test]
fn only_the_original_unmount_sequence_can_complete() {
    let address = local();
    let mut child = exit(false);
    let old = LostUnc::after_exit(&mut child, Path::new(ROOT), address.port()).unwrap();
    let mut client = Client::connect(address, 10, 10);
    let mut path = Writer::new();
    path.opaque(EXPORT);
    assert_eq!(client.call(NFS, 14, &[]).0, 1);
    assert_eq!(client.call(MOUNT, 1, path.as_bytes()).0, 3);
    assert_eq!(client.call(MOUNT, 4, &[]).0, 3);
    let mut wrong = Writer::new();
    wrong.opaque(b"/65be8dc6e9654ba7918ef60d0c95e036");
    assert_eq!(client.call(MOUNT, 3, wrong.as_bytes()).0, 4);
    let mut trailing = Writer::new();
    trailing.opaque(EXPORT).u32(0);
    assert_eq!(client.call(MOUNT, 3, trailing.as_bytes()).0, 4);
    assert_eq!(client.call(MOUNT, 3, path.as_bytes()), (0, Vec::new()));
    drop(client);
    let mut final_peer = Client::connect(address, 10, 10);
    assert_eq!(final_peer.call(MOUNT, 4, &[0; 4]).0, 4);
    assert_eq!(final_peer.call(MOUNT, 4, &[]), (0, Vec::new()));
    drop(final_peer);
    old.wait().unwrap();
    TcpListener::bind(address).unwrap();
}

#[test]
fn invalid_receipts_and_an_occupied_address_never_listen() {
    let addr = local();
    let mut clean = exit(true);
    assert!(LostUnc::after_exit(&mut clean, Path::new(ROOT), addr.port()).is_err());
    let mut child = exit(false);
    for port in [0, 111] {
        assert!(
            matches!(LostUnc::after_exit(&mut child, Path::new(ROOT), port), Err(e) if e.kind()==io::ErrorKind::InvalidInput)
        );
    }
    for path in [
        ROOT.replace(HOST, "127.0.0.2"),
        ROOT.replace(HOST, "192.0.2.5"),
        ROOT.replace(HOST, "localhost"),
        format!("{ROOT}\\file"),
        format!(r"{ROOT}\{}", &ROOT[ROOT.len() - 32..]),
        format!(r"{ROOT}\1234567890abcdef1234567890abcdef\file"),
        format!(r"{ROOT}\1234567890abcdef1234567890abcdeF"),
        format!(r"\\{HOST}\layerfs"),
        format!(r"\\{HOST}\layerfs\1234567890abcdef1234567890abcdeF"),
        format!(r"\\{HOST}\layerfs\1234567890abcdef1234567890abcdef\file"),
        ROOT.to_ascii_uppercase(),
        ROOT[..ROOT.len() - 1].to_owned(),
    ] {
        assert!(
            matches!(LostUnc::after_exit(&mut child,Path::new(&path),addr.port()), Err(e) if e.kind()==io::ErrorKind::InvalidInput)
        );
    }
    let occupied = TcpListener::bind(addr).unwrap();
    assert!(LostUnc::after_exit(&mut child, Path::new(ROOT), addr.port()).is_err());
    assert_eq!(occupied.local_addr().unwrap(), addr);
}

#[test]
fn cancellation_joins_even_with_a_partial_record() {
    let addr = local();
    let mut child = exit(false);
    let old = LostUnc::after_exit(&mut child, Path::new(ROOT), addr.port()).unwrap();
    let mut socket = TcpStream::connect_timeout(&addr, Duration::from_secs(3)).unwrap();
    socket
        .set_write_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    socket.write_all(&[0x80, 0]).unwrap();
    let start = Instant::now();
    drop(old);
    assert!(start.elapsed() < Duration::from_secs(3));
    TcpListener::bind(addr).unwrap();
}

#[test]
fn a_lost_writable_unc_observes_the_listed_mount_only() {
    let address = local();
    let mut child = exit(false);
    let root = format!(r"\\{HOST}\layerfs\1234567890abcdef1234567890abcdef");
    let recovered = LostUnc::after_exit(&mut child, Path::new(&root), address.port()).unwrap();
    let mut peer = Client::connect(address, 10, 10);
    let mut other = Writer::new();
    other.opaque(b"/1234567890abcdef1234567890abcdef");
    assert_eq!(peer.call(MOUNT, 3, other.as_bytes()).0, 4);
    let mut actual = Writer::new();
    actual.opaque(b"/layerfs");
    assert_eq!(peer.call(MOUNT, 3, actual.as_bytes()), (0, Vec::new()));
    assert_eq!(peer.call(MOUNT, 4, &[]), (0, Vec::new()));
    drop(peer);
    recovered.wait().unwrap();
    TcpListener::bind(address).unwrap();
}
