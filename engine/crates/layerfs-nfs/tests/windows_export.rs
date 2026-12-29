//! Exercise the shared NFS server with Windows sockets and real mount ownership.
//! MOUNT and read-only rejections should need no namespace request.
#![cfg(windows)]

#[path = "windows_export/admission.rs"]
mod admission;
#[allow(dead_code)]
#[path = "support/client.rs"]
mod client;
#[path = "windows_export/lost.rs"]
mod lost;
#[path = "windows_export/unc.rs"]
mod unc;

use client::Client;
use layerfs_nfs::{ExportConfig, Server};
use layerfs_overlay::{KernelMount, Overlay, ProfileConfig};
use layerfs_vfs::ports::mount::{Fence, MountServices, RequestServices, ServiceError};
use std::{
    fs, io,
    net::TcpListener,
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc,
    },
    thread,
    time::Duration,
};

#[derive(Default)]
struct NoRequest(AtomicUsize);

impl MountServices for NoRequest {
    fn request(&self, _: &Fence) -> Result<Arc<dyn RequestServices>, ServiceError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Err(io::Error::other("unexpected filesystem request").into())
    }
}

struct Fixture {
    dir: PathBuf,
    db: Overlay,
    mount: KernelMount,
    services: Arc<NoRequest>,
}

impl Fixture {
    fn open(case: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("nfs-export-{case}-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let db = Overlay::create(&dir.join("overlay.sqlite"), ProfileConfig::default()).unwrap();
        db.open_workspace([23; 32]).unwrap();
        let mount = db.create_kernel_mount_named(73, false).unwrap();
        Self {
            dir,
            db,
            mount,
            services: Arc::default(),
        }
    }
    fn start(&self, config: ExportConfig) -> io::Result<Server> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        Server::start(listener, self.services.clone(), self.mount, config)
    }
    fn unc(&self) -> Server {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut cfg = config();
        cfg.windows_client = true;
        Server::start_windows_unc(listener, self.services.clone(), self.mount, cfg).unwrap()
    }
    fn finish(self) {
        assert_eq!(self.services.0.load(Ordering::Relaxed), 0);
        assert_eq!(self.db.retained_kernel_mount().unwrap(), Some(self.mount));
        self.db.revoke_kernel_mount(self.mount).unwrap();
        self.db.close().unwrap();
        self.db.close_database().unwrap();
        fs::remove_file(self.dir.join("overlay.sqlite")).unwrap();
        fs::remove_dir(self.dir).unwrap();
    }
}

fn config() -> ExportConfig {
    ExportConfig::writable("/work".to_owned(), 501, 20)
}

#[test]
fn rejected_server_cannot_acquire_or_remove_a_spill_directory() {
    let fixture = Fixture::open("spill");
    let dir = fixture.dir.join("not-owned");
    let file = dir.join("sentinel");
    fs::create_dir(&dir).unwrap();
    fs::write(&file, b"pre-existing").unwrap();
    for read_only in [true, false] {
        let mut export = config();
        export.read_only = read_only;
        export.companion_spill_dir = Some(dir.clone());
        let mut unc = export.clone();
        unc.windows_client = true;
        let failure = fixture
            .start(export)
            .err()
            .expect("server accepted a spill path");
        assert_eq!(failure.kind(), io::ErrorKind::Unsupported);
        assert_eq!(fs::read(&file).unwrap(), b"pre-existing");
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let refused =
            Server::start_windows_unc(listener, fixture.services.clone(), fixture.mount, unc)
                .err()
                .expect("Windows UNC accepted a spill path");
        assert_eq!(refused.kind(), io::ErrorKind::Unsupported);
        assert_eq!(fs::read(&file).unwrap(), b"pre-existing");
        assert_eq!(
            fixture.db.retained_kernel_mount().unwrap(),
            Some(fixture.mount)
        );
    }
    fs::remove_file(file).unwrap();
    fs::remove_dir(dir).unwrap();
    fixture.finish();
}

#[test]
fn read_only_mount_keeps_its_path_private_and_refuses_write_without_a_request() {
    let fixture = Fixture::open("readonly");
    let mut export = config();
    export.read_only = true;
    let mut server = fixture.start(export).unwrap();
    let mut client = Client::connect(server.local_addr(), 501, 20);
    assert!(!server.mount_replied());
    assert_eq!(client.try_mnt("/wrong"), Err(client::NOENT));
    assert!(!server.mount_replied());
    let root = client.mnt("/work");
    assert!(!root.is_empty());
    assert!(matches!(client.write(&root, 0, b"no"), Err(client::ROFS)));
    // This next RPC on the same stream could only be answered after MNT.
    assert!(server.mount_replied());
    let counts = server.counters();
    assert!(counts.iter().any(|c| c.procedure == "MNT" && c.calls == 2));
    assert!(counts
        .iter()
        .any(|c| c.procedure == "WRITE" && c.calls == 1));
    drop(client);
    server.shutdown();
    assert!(server.exited() && server.joined());
    fixture.finish();
}

#[test]
fn shutdown_joins_a_connected_peer_even_when_it_keeps_the_socket_open() {
    let fixture = Fixture::open("idle");
    let mut server = fixture.start(config()).unwrap();
    let mut client = Client::connect(server.local_addr(), 501, 20);
    assert!(!client.mnt("/work").is_empty());
    let (tx, rx) = mpsc::channel();
    let worker = thread::spawn(move || {
        server.shutdown();
        let _ = tx.send((server.exited(), server.joined()));
    });
    let stopped = rx.recv_timeout(Duration::from_secs(3));
    drop(client);
    worker.join().unwrap();
    assert_eq!(stopped.unwrap(), (true, true));
    fixture.finish();
}

#[test]
fn a_new_client_can_displace_an_unnamed_peer_without_evicting_a_mounted_client() {
    let fixture = Fixture::open("eviction");
    let mut server = fixture.start(config()).unwrap();
    let addr = server.local_addr();
    let mut live = Client::connect(addr, 501, 20);
    let root = live.mnt("/work");
    let mut unnamed = Vec::new();
    for _ in 1..layerfs_nfs::CONNECTIONS_HELD {
        let mut peer = Client::connect(addr, 501, 20);
        assert_eq!(peer.call(client::NFS, 0, &[]), (0, Vec::new()));
        unnamed.push(peer);
    }
    let mut next = Client::connect(addr, 501, 20);
    assert_eq!(next.mnt("/work"), root);
    assert_eq!(live.mnt("/work"), root);
    server.shutdown();
    assert!(server.exited() && server.joined());
    drop((live, next, unnamed));
    fixture.finish();
}

#[test]
fn partial_record_marker_does_not_hold_shutdown() {
    use layerfs_nfs::protocol::rpc::{write_record, Records};
    use std::{io::Write, net::TcpStream};

    let fixture = Fixture::open("marker");
    let mut server = fixture.start(config()).unwrap();
    let timeout = Duration::from_secs(3);
    let mut stream = TcpStream::connect_timeout(&server.local_addr(), timeout).unwrap();
    stream.set_read_timeout(Some(timeout)).unwrap();
    stream.set_write_timeout(Some(timeout)).unwrap();
    let ping: Vec<_> = [1, 0, 2, client::NFS, 3, 0, 0, 0, 0, 0]
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect();
    write_record(&mut stream, &ping).unwrap();
    let reply = Records::new().read(&mut stream).unwrap().unwrap();
    assert_eq!(&reply[..4], &1u32.to_be_bytes());
    stream.write_all(&[0x80, 0]).unwrap();
    let (tx, rx) = mpsc::channel();
    let worker = thread::spawn(move || {
        server.shutdown();
        let _ = tx.send((server.exited(), server.joined()));
    });
    let stopped = rx.recv_timeout(timeout);
    drop(stream);
    worker.join().unwrap();
    assert_eq!(stopped.unwrap(), (true, true));
    fixture.finish();
}

// Keep the RPC codec and the test client shared with the Unix tests.
mod discovery {
    use super::{config, Fixture};
    use crate::client::{Client, MOUNT, NFS};
    use layerfs_nfs::protocol::{
        rpc::{write_record, Records},
        xdr::{Reader, Writer},
    };
    use std::{
        io::{Read, Write},
        net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket},
        time::Duration,
    };
    const WAIT: Duration = Duration::from_secs(4);
    const LOCAL: Ipv4Addr = Ipv4Addr::LOCALHOST;

    // A port chosen for TCP alone can be reserved for UDP (and vice versa)
    // on Windows. Require a pair before testing which side releases a bind.
    // Keep these explicit test ports below this host's dynamic range.
    pub(super) fn pair(index: u16) -> SocketAddr {
        let port = 20000 + ((std::process::id() % 1800) as u16) * 6 + index;
        let addr = SocketAddr::new(LOCAL.into(), port);
        let _tcp = TcpListener::bind(addr).expect("test requires a free TCP port");
        let _udp = UdpSocket::bind(addr).expect("test requires the same free UDP port");
        addr
    }

    fn dial(addr: SocketAddr) -> TcpStream {
        let stream = TcpStream::connect_timeout(&addr, WAIT).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        stream.set_write_timeout(Some(WAIT)).unwrap();
        stream
    }
    fn query(version: u32, procedure: u32, args: &[u32]) -> Vec<u8> {
        let mut data = Writer::new();
        for v in [123, 0, 2, 100_000, version, procedure, 0, 0, 0, 0]
            .iter()
            .chain(args)
        {
            data.u32(*v);
        }
        data.into_bytes()
    }
    fn result(bytes: &[u8]) -> Vec<u32> {
        let mut reader = Reader::new(bytes);
        for v in [123, 1, 0, 0, 0] {
            assert_eq!(reader.u32().unwrap(), v);
        }
        let mut rest = Vec::new();
        while reader.remaining() > 0 {
            rest.push(reader.u32().unwrap());
        }
        rest
    }
    fn udp(addr: SocketAddr, request: &[u8]) -> Vec<u32> {
        let socket = UdpSocket::bind((LOCAL, 0)).unwrap();
        socket.set_read_timeout(Some(WAIT)).unwrap();
        socket.send_to(request, addr).unwrap();
        let mut buf = [0u8; 512];
        let (n, from) = socket.recv_from(&mut buf).unwrap();
        assert_eq!(from, addr);
        result(&buf[..n])
    }
    fn tcp(addr: SocketAddr, request: &[u8]) -> Vec<u32> {
        let mut stream = dial(addr);
        write_record(&mut stream, request).unwrap();
        let record = Records::new().read(&mut stream).unwrap().unwrap();
        result(&record)
    }

    #[test]
    fn tcp_and_udp_only_advertise_the_live_loopback_server() {
        let fixture = Fixture::open("mapper");
        let mut server = fixture.start(config()).unwrap();
        let known = server.local_addr();
        let port = u32::from(known.port());
        let mut direct = Client::connect(known, 501, 20);
        for proc in [2, 5] {
            assert_eq!(direct.call(MOUNT, proc, &[]), (0, vec![0, 0, 0, 0]));
        }
        let handle = direct.mnt("/work");
        let addr = server.publish_port(pair(0).port()).unwrap();
        assert!(server.serving());
        assert!(server.publish_port(0).is_err());
        assert_eq!(addr.ip(), LOCAL);
        assert_ne!(addr, known);
        for exchange in [tcp, udp] {
            assert_eq!(exchange(addr, &query(2, 0, &[])), [0]);
            for program in [MOUNT, NFS] {
                assert_eq!(exchange(addr, &query(2, 3, &[program, 3, 6, 0])), [0, port]);
                assert_eq!(exchange(addr, &query(2, 3, &[program, 3, 17, 0])), [0, 0]);
                assert_eq!(exchange(addr, &query(2, 3, &[program, 2, 6, 0])), [0, 0]);
            }
            assert_eq!(
                exchange(addr, &query(2, 4, &[])),
                [0, 1, MOUNT, 3, 6, port, 1, NFS, 3, 6, port, 0]
            );
        }

        assert!(server.serving());
        server.stop_discovery().unwrap();
        assert!(TcpStream::connect_timeout(&addr, WAIT).is_err());
        UdpSocket::bind(addr).unwrap();
        assert_eq!(direct.mnt("/work"), handle);
        drop(direct);
        server.shutdown();
        assert!(!server.serving());
        assert!(server.publish_port(0).is_err());
        fixture.finish();
    }

    #[test]
    fn refuse_conflicts_and_non_private_names() {
        let fixture = Fixture::open("busy");
        for path in ["/", "relative", "/a/b", "/..", "/a\\b", "/hello\u{0}"] {
            assert_eq!(
                fixture
                    .start(layerfs_nfs::ExportConfig::writable(
                        path.to_owned(),
                        501,
                        20
                    ))
                    .err()
                    .unwrap()
                    .kind(),
                std::io::ErrorKind::InvalidInput
            );
        }
        let mut server = fixture.start(config()).unwrap();
        let occupied = TcpListener::bind(pair(1)).unwrap();
        let taken = occupied.local_addr().unwrap();
        assert!(server.publish_port(taken.port()).is_err());
        let available_udp = UdpSocket::bind(taken).unwrap();
        let held = UdpSocket::bind(pair(2)).unwrap();
        let taken = held.local_addr().unwrap();
        assert!(server.publish_port(taken.port()).is_err());
        let available_tcp = TcpListener::bind(taken).unwrap();

        assert_eq!(
            occupied.local_addr().unwrap(),
            available_udp.local_addr().unwrap()
        );
        assert_eq!(
            held.local_addr().unwrap(),
            available_tcp.local_addr().unwrap()
        );
        assert!(server.serving());
        let mut direct = Client::connect(server.local_addr(), 501, 20);
        assert!(!direct.mnt("/work").is_empty());
        drop(direct);
        server.shutdown();
        fixture.finish();
    }
    #[test]
    fn discovery_owns_partial_queries_until_detach() {
        let fixture = Fixture::open("partial");
        let mut server = fixture.start(config()).unwrap();
        let reserved = pair(3);
        assert_eq!(server.publish_port(reserved.port()).unwrap(), reserved);
        let mut partial = dial(reserved);
        partial.write_all(&[0x80, 0, 0, 120, 1]).unwrap();
        let mut client = dial(reserved);
        let req = query(2, 3, &[NFS, 3, 6, 0]);
        for part in [&req[..5], &req[5..]] {
            let marker = part.len() as u32 | if part.len() == 5 { 0 } else { 1 << 31 };
            client.write_all(&marker.to_be_bytes()).unwrap();
            client.write_all(part).unwrap();
        }
        let record = Records::new().read(&mut client).unwrap().unwrap();
        assert_eq!(result(&record), [0, u32::from(server.local_addr().port())]);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let owner = &mut server;
            scope.spawn(move || tx.send(owner.stop_discovery()).unwrap());
            let ended = rx.recv_timeout(WAIT);
            drop((partial, client));
            ended.expect("discovery waited for idle clients").unwrap();
        });

        server.shutdown();
        fixture.finish();
    }
    #[test]
    fn invalid_requests_cannot_register_or_forward_and_oversize_fragments_close() {
        let fixture = Fixture::open("bad-query");
        let mut server = fixture.start(config()).unwrap();
        let addr = server.publish_port(pair(4).port()).unwrap();
        for proc in [1, 2, 5, 6] {
            assert_eq!(udp(addr, &query(2, proc, &[NFS, 3, 6, 22])), [3]);
        }
        assert_eq!(tcp(addr, &query(3, 3, &[NFS, 3, 6, 0])), [2, 2, 2]);
        assert_eq!(tcp(addr, &query(2, 3, &[NFS, 3, 6])), [4]);
        assert_eq!(udp(addr, &query(2, 3, &[NFS, 3, 6, 0, 55])), [4]);
        assert_eq!(udp(addr, &query(2, 3, &[123, 3, 6, 0])), [0, 0]);
        let mut stream = dial(addr);
        stream
            .write_all(&[0, 0, 0, 2, 1, 2, 0x80, 0, 4, 0])
            .unwrap();
        let mut byte = [0];
        match stream.read(&mut byte) {
            Ok(0) => {}
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
            other => panic!("a 1026-byte record must close: {other:?}"),
        }
        assert_eq!(
            tcp(addr, &query(2, 3, &[NFS, 3, 6, 0])),
            [0, u32::from(server.local_addr().port())]
        );

        server.shutdown();
        assert!(!server.serving());
        UdpSocket::bind(addr).unwrap();
        assert!(TcpStream::connect_timeout(&addr, WAIT).is_err());
        fixture.finish();
    }
}

#[test]
fn direct_drain_has_to_observe_all_peers_closed_before_sealing_admission() {
    let fixture = Fixture::open("seal");
    let mut server = fixture.start(config()).unwrap();
    let mut a = Client::connect(server.local_addr(), 501, 20);
    let mut b = Client::connect(server.local_addr(), 501, 20);
    let root = a.mnt(server.path());
    assert_eq!(root, b.mnt(server.path()));
    drop(a);
    assert_eq!(
        server.seal_direct(Duration::ZERO).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert!(server.serving());
    // A refused seal did not silently disconnect a peer.
    assert_eq!(b.mnt(server.path()), root);
    drop(b);
    server.seal_direct(Duration::from_secs(2)).unwrap();
    assert!(!server.serving());
    assert!(server.publish_port(0).is_err());
    assert_eq!(server.shutdown().retained, 0);
    assert!(server.joined());
    fixture.finish();
}
#[test]
fn portmapper_is_incompatible_with_a_direct_client_fence() {
    let fixture = Fixture::open("mixed");
    let mut server = fixture.start(config()).unwrap();
    let addr = discovery::pair(5);
    assert_eq!(server.publish_port(addr.port()).unwrap(), addr);
    assert_eq!(
        server.seal_direct(Duration::ZERO).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    assert!(server.serving());
    server.stop_discovery().unwrap();
    server.shutdown();
    fixture.finish();
}

#[test]
fn unc_drain_refuses_the_lost_end_of_a_buffered_record() {
    use layerfs_nfs::protocol::rpc::Records;
    use std::{
        io::{Read, Write},
        net::{Shutdown, TcpStream},
    };
    let fixture = Fixture::open("lost-record");
    let mut server = fixture.unc();
    assert!(server.seal_unc().is_err());
    let mut client = Client::connect(server.local_addr(), 501, 20);
    assert!(!client.mnt("/work").is_empty());
    let wait = Duration::from_secs(3);
    let mut second = TcpStream::connect_timeout(&server.local_addr(), wait).unwrap();
    second.set_read_timeout(Some(wait)).unwrap();
    second.set_write_timeout(Some(wait)).unwrap();
    let mut data: Vec<_> = [0x80000028, 1, 0, 2, client::NFS, 3, 0, 0, 0, 0, 0]
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect();
    data.extend([0x80, 0]);
    second.write_all(&data).unwrap();
    second.shutdown(Shutdown::Write).unwrap();
    let response = Records::new().read(&mut second).unwrap().unwrap();
    assert_eq!(&response[..4], &1u32.to_be_bytes());
    assert_eq!(second.read(&mut [0]).unwrap(), 0);
    assert!(server.mount_replied());
    assert!(server.seal_unc().is_err());
    // No successful release and no change to the other client's root.
    assert!(!client.mnt("/work").is_empty());
    server.shutdown();
    assert!(server.joined());
    fixture.finish();
}

#[test]
fn trailing_mount_arguments_never_qualify_a_release() {
    use layerfs_nfs::protocol::xdr::Writer;
    let fixture = Fixture::open("bad-mnt");
    let mut server = fixture.unc();
    let mut peer = Client::connect(server.local_addr(), 501, 20);
    let mut args = Writer::new();
    args.opaque(b"/work").u32(7);
    // RPC GARBAGE_ARGS. A subsequent NULL delimits processing on this stream.
    let bad = peer.call(client::MOUNT, 1, args.as_bytes());
    assert_eq!(peer.call(client::MOUNT, 0, &[]), (0, Vec::new()));
    assert!(!server.mount_replied());
    assert_eq!(bad, (4, Vec::new()));
    assert!(server.seal_unc().is_err());
    assert!(!peer.mnt("/work").is_empty());
    server.shutdown();
    assert!(server.joined());
    fixture.finish();
}

#[test]
fn a_completed_unmount_can_seal_without_an_extra_rpc() {
    use layerfs_nfs::protocol::xdr::Writer;
    let fixture = Fixture::open("last-reply");
    let mut server = fixture.unc();
    let mut peer = Client::connect(server.local_addr(), 501, 20);
    assert!(!peer.mnt("/work").is_empty());
    let mut args = Writer::new();
    args.opaque(b"/work");
    assert_eq!(
        peer.call(client::MOUNT, 3, args.as_bytes()),
        (0, Vec::new())
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while server.unmount_replies() == 0 {
        assert!(std::time::Instant::now() < deadline);
        thread::yield_now();
    }
    assert_eq!(server.unmount_replies(), 1);
    server.seal_unc().unwrap();
    server.shutdown();
    assert!(server.joined());
    fixture.finish();
}

#[test]
fn only_replies_to_complete_matching_umnt_requests_count() {
    use layerfs_nfs::protocol::xdr::Writer;
    let fixture = Fixture::open("observed");
    let mut server = fixture.start(config()).unwrap();
    let mut peer = Client::connect(server.local_addr(), 501, 20);
    let root = peer.mnt("/work");
    assert!(!root.is_empty());
    let mut unmount = |procedure, asked: Option<&[u8]>, extra| {
        let mut arg = Writer::new();
        if let Some(name) = asked {
            arg.opaque(name);
        }
        if extra {
            arg.u32(7);
        }
        assert_eq!(
            peer.call(client::MOUNT, procedure, arg.as_bytes()),
            (0, Vec::new())
        );
        // Delimit the previous reply write on the same connection.
        assert_eq!(peer.call(client::MOUNT, 0, &[]), (0, Vec::new()));
        server.unmount_replies()
    };
    assert_eq!(unmount(4, None, false), 0);
    assert_eq!(unmount(3, Some(b"/other"), false), 0);
    assert_eq!(unmount(3, Some(b"/work"), true), 0);
    assert_eq!(unmount(3, Some(b"/work"), false), 1);
    assert_eq!(unmount(3, Some(b"/work/"), false), 2);
    assert_eq!(peer.mnt("/work"), root);
    server.shutdown();
    assert!(server.joined());
    fixture.finish();
}

#[test]
fn direct_and_drive_drains_refuse_an_incomplete_last_record() {
    const WAIT: Duration = Duration::from_secs(4);
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpStream};
    for drive in [false, true] {
        let fixture = Fixture::open(if drive { "drive-tail" } else { "direct-tail" });
        let mut cfg = config();
        cfg.windows_client = drive;
        let mut server = fixture.start(cfg).unwrap();
        let mut peer = TcpStream::connect_timeout(&server.local_addr(), WAIT).unwrap();
        peer.set_read_timeout(Some(WAIT)).unwrap();
        peer.set_write_timeout(Some(WAIT)).unwrap();
        peer.write_all(&[0x80, 0]).unwrap();
        peer.shutdown(Shutdown::Write).unwrap();
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        drop(peer);
        let error = server.seal_direct(Duration::from_secs(2)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert_eq!(error.to_string(), "NFS record completion unknown");
        server.shutdown();
        assert!(server.joined());
        fixture.finish();
    }
}

#[test]
fn a_named_direct_or_drive_peer_cannot_be_sealed_as_unc() {
    for drive in [false, true] {
        let fixture = Fixture::open(if drive { "drive-mode" } else { "direct-mode" });
        let mut cfg = config();
        cfg.windows_client = drive;
        let mut server = fixture.start(cfg).unwrap();
        let mut peer = Client::connect(server.local_addr(), 501, 20);
        let root = peer.mnt("/work");
        let mut args = layerfs_nfs::protocol::xdr::Writer::new();
        args.opaque(b"/work");
        assert_eq!(
            peer.call(client::MOUNT, 3, args.as_bytes()),
            (0, Vec::new())
        );
        // Wait for publication to isolate mode selection from the
        // separate last-reply race covered on a real UNC server below.
        let until = std::time::Instant::now() + Duration::from_secs(3);
        while server.unmount_replies() == 0 {
            assert!(std::time::Instant::now() < until);
            thread::yield_now();
        }
        assert_eq!(server.unmount_replies(), 1);
        assert!(server.mount_replied());
        assert_eq!(
            server.seal_unc().unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(peer.mnt("/work"), root);
        drop(peer);
        server.seal_direct(Duration::from_secs(2)).unwrap();
        server.shutdown();
        assert!(server.joined());
        fixture.finish();
    }
}

#[test]
fn a_unc_export_requires_the_unc_acknowledgement() {
    let fixture = Fixture::open("unc-mode");
    let mut server = fixture.unc();
    assert_eq!(
        server.seal_direct(Duration::ZERO).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    let mut peer = Client::connect(server.local_addr(), 501, 20);
    assert!(!peer.mnt("/work").is_empty());
    assert_eq!(peer.call(client::MOUNT, 0, &[]), (0, Vec::new()));
    // The client already received the reply. No observation RPC or sleep
    // should be needed to let the server finish its bookkeeping.
    server.seal_unc().unwrap();
    server.shutdown();
    assert!(server.joined());
    fixture.finish();
}

// Seeded record-framing check supplied by the second independent reviewer.
mod fragmented {
    use layerfs_nfs::protocol::rpc::Records;
    use std::io::{self, Read};

    struct ShortReads<'a> {
        bytes: &'a [u8],
        limit: usize,
    }

    impl Read for ShortReads<'_> {
        fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
            let count = dst.len().min(self.limit);
            self.bytes.read(&mut dst[..count])
        }
    }

    #[test]
    fn fragmented_overlapping_writes_preserve_order_and_detect_a_lost_tail() {
        const SEED: u64 = 0x1703_baad_51ce;
        eprintln!("seed={SEED:#x}");
        let mut state = SEED;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };

        for case in 0..32 {
            let mut writes = Vec::new();
            for _ in 0..12 {
                let offset = (next() % 32) as u8;
                let len = 1 + (next() % 32) as usize;
                let data: Vec<u8> = (0..len).map(|_| next() as u8).collect();
                writes.push((offset, data));
            }

            for reverse in [false, true] {
                if reverse {
                    writes.reverse();
                }
                let mut wire = Vec::new();
                let mut expected = [0u8; 64];
                for (offset, data) in &writes {
                    let start = usize::from(*offset);
                    expected[start..start + data.len()].copy_from_slice(data);

                    // Synthetic write payload. Encode RPC record markers independently.
                    let mut body = vec![*offset];
                    body.extend_from_slice(data);
                    let mut rest = body.as_slice();
                    while !rest.is_empty() {
                        let count = rest.len().min(1 + (next() % 9) as usize);
                        let last = if count == rest.len() { 1u32 << 31 } else { 0 };
                        wire.extend_from_slice(&(last | count as u32).to_be_bytes());
                        wire.extend_from_slice(&rest[..count]);
                        rest = &rest[count..];
                    }
                }

                for truncated in [false, true] {
                    let mut input = ShortReads {
                        bytes: &wire[..wire.len() - usize::from(truncated)],
                        limit: 1 + (next() % 96) as usize,
                    };
                    let mut records = Records::new();
                    let mut actual = [0u8; 64];
                    for (index, (offset, data)) in writes.iter().enumerate() {
                        let result = records.read(&mut input);
                        if truncated && index + 1 == writes.len() {
                            assert!(
                                result.is_err(),
                                "seed={SEED:#x} case={case} reverse={reverse}"
                            );
                            break;
                        }
                        let record = result.unwrap().expect("complete record");
                        assert_eq!(record.first(), Some(offset));
                        assert_eq!(&record[1..], data.as_slice());
                        let at = usize::from(record[0]);
                        actual[at..at + record.len() - 1].copy_from_slice(&record[1..]);
                    }
                    if !truncated {
                        assert_eq!(
                            actual, expected,
                            "seed={SEED:#x} case={case} reverse={reverse}"
                        );
                        assert!(records.read(&mut input).unwrap().is_none());
                    }
                }
            }
        }
    }
}

#[test]
fn a_drive_requires_a_successful_grant_and_a_refusal_does_not_end_it() {
    let fixture = Fixture::open("drive-grant");
    let mut cfg = config();
    cfg.windows_client = true;
    let mut server = fixture.start(cfg).unwrap();
    assert!(!server.mount_replied());
    assert!(!server.mount_reply_pending_or_sent());
    assert!(server.seal_direct(Duration::from_secs(2)).is_err());
    assert!(server.serving());
    let mut client = Client::connect(server.local_addr(), 501, 20);
    assert!(!client.mnt("/work").is_empty());
    drop(client);
    server.seal_direct(Duration::from_secs(2)).unwrap();
    assert!(server.mount_replied());
    server.shutdown();
    assert!(server.joined());
    fixture.finish();
}

#[test]
fn the_first_grant_can_be_followed_immediately_by_unc_close_with_idle_peers() {
    let fixture = Fixture::open("unc-first-grant");
    let mut server = fixture.unc();
    let mut idle = Vec::new();
    for _ in 0..3 {
        let mut peer = Client::connect(server.local_addr(), 501, 20);
        assert_eq!(peer.call(client::MOUNT, 0, &[]), (0, Vec::new()));
        idle.push(peer);
    }
    assert!(server.seal_unc().is_err());
    assert!(!server.mount_replied());
    assert!(server.serving());
    let mut peer = Client::connect(server.local_addr(), 501, 20);
    assert!(!peer.mnt("/work").is_empty());
    assert!(server.mount_reply_pending_or_sent());
    server.seal_unc().unwrap();
    assert!(server.mount_replied());
    server.shutdown();
    assert!(server.joined());
    drop(peer);
    drop(idle);
    fixture.finish();
}

#[test]
fn an_active_unc_request_refuses_seal_and_the_connection_can_continue() {
    use std::sync::Mutex;
    const BOUND: Duration = Duration::from_secs(3);
    struct InRequest {
        admitted: mpsc::SyncSender<()>,
        release: Mutex<mpsc::Receiver<()>>,
    }
    impl MountServices for InRequest {
        fn request(&self, _: &Fence) -> Result<Arc<dyn RequestServices>, ServiceError> {
            self.admitted.try_send(()).unwrap();
            self.release.lock().unwrap().recv_timeout(BOUND).unwrap();
            Err(io::Error::other("deliberate GETATTR error").into())
        }
    }

    let fixture = Fixture::open("unc-in-request");
    let (admitted, started) = mpsc::sync_channel(1);
    let (finish, release) = mpsc::sync_channel(1);
    let mut cfg = config();
    cfg.windows_client = true;
    let mut server = Server::start_windows_unc(
        TcpListener::bind(("127.0.0.1", 0)).unwrap(),
        Arc::new(InRequest {
            admitted,
            release: Mutex::new(release),
        }),
        fixture.mount,
        cfg,
    )
    .unwrap();
    let mut peer = Client::connect(server.local_addr(), 501, 20);
    let root = peer.mnt("/work");
    assert!(server.mount_reply_pending_or_sent());
    let (done, completion) = mpsc::sync_channel(1);
    let worker = thread::spawn(move || {
        assert!(matches!(peer.getattr(&root), Err(5))); // NFS3ERR_IO
        assert_eq!(peer.call(client::MOUNT, 0, &[]), (0, Vec::new()));
        done.send(peer).ok();
    });
    started.recv_timeout(BOUND).unwrap();
    assert_eq!(
        server.seal_unc().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert!(server.serving());
    finish.send(()).unwrap();
    let peer = completion.recv_timeout(BOUND).unwrap();
    worker.join().unwrap();
    server.seal_unc().unwrap();
    server.shutdown();
    assert!(server.joined());
    drop(peer);
    fixture.finish();
}
