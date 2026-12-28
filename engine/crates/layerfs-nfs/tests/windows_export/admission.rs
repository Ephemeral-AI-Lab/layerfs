//! Receipt and interruption at the Windows connection boundary.
use super::*;

#[test]
fn a_half_closed_tail_cannot_pass_a_direct_or_drive_drain_before_registration() {
    use std::{
        io::Write,
        net::{Shutdown, TcpStream},
    };
    for drive in [false, true] {
        let fixture = Fixture::open(if drive {
            "drive-queued"
        } else {
            "direct-queued"
        });
        let mut cfg = config();
        cfg.windows_client = drive;
        // For the direct case the kernel can already have accepted the
        // client into the listen queue when the service starts. For drive
        // mode first establish the grant on an independent connection.
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let wait = Duration::from_secs(3);
        let send_tail = || {
            let mut tail = TcpStream::connect_timeout(&address, wait).unwrap();
            tail.set_write_timeout(Some(wait)).unwrap();
            tail.write_all(&[0x80, 0]).unwrap();
            tail.shutdown(Shutdown::Write).unwrap();
            tail
        };
        let queued = (!drive).then(send_tail);
        let mut server =
            Server::start(listener, fixture.services.clone(), fixture.mount, cfg).unwrap();
        if drive {
            let mut mounted = Client::connect(address, 501, 20);
            assert!(!mounted.mnt("/work").is_empty());
        }
        let _tail = queued.unwrap_or_else(send_tail);
        // No read of the server's EOF here. Finish can reach the listener
        // before its normal accept thread has registered this connection.
        let error = server.seal_direct(wait).unwrap_err();
        assert_eq!(error.to_string(), "NFS record completion unknown");
        server.shutdown();
        assert!(server.joined());
        fixture.finish();
    }
}

#[test]
fn a_rejected_connection_consistently_prevents_release() {
    use std::{io::Read, net::TcpStream};
    let fixture = Fixture::open("refused-admission");
    let mut server = fixture.unc();
    let addr = server.local_addr();
    let peers = (0..layerfs_nfs::CONNECTIONS_HELD)
        .map(|_| {
            let mut peer = Client::connect(addr, 501, 20);
            assert!(!peer.mnt("/work").is_empty());
            peer
        })
        .collect::<Vec<_>>();
    let wait = Duration::from_secs(3);
    // Exhaust admission without changing the machine's descriptor limit.
    // This reaches the same failure latch as socket or worker setup errors.
    let mut excess = TcpStream::connect_timeout(&addr, wait).unwrap();
    excess.set_read_timeout(Some(wait)).unwrap();
    match excess.read(&mut [0]) {
        Ok(0) => {}
        Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {}
        other => panic!("expected admission refusal, got {other:?}"),
    }
    drop(peers);
    assert!(server.seal_unc().is_err());
    assert!(!server.serving());
    assert!(server.mount_replied());
    server.shutdown();
    assert!(server.joined());
    fixture.finish();
}

#[test]
fn an_interrupted_export_reports_custody_before_a_blocked_request_returns() {
    use layerfs_nfs::protocol::{rpc::write_record, xdr::Writer};
    use std::{net::TcpStream, sync::Mutex};
    const BOUND: Duration = Duration::from_secs(4);
    struct Block {
        entered: mpsc::SyncSender<()>,
        go: Mutex<mpsc::Receiver<()>>,
        finished: mpsc::SyncSender<bool>,
        ended: mpsc::SyncSender<()>,
    }
    impl MountServices for Block {
        fn request(&self, _: &Fence) -> Result<Arc<dyn RequestServices>, ServiceError> {
            self.entered.try_send(()).unwrap();
            let told = self.go.lock().unwrap().recv_timeout(BOUND).is_ok();
            self.finished.try_send(told).unwrap();
            Err(io::Error::other("deliberate GETATTR interruption").into())
        }
    }
    impl Drop for Block {
        fn drop(&mut self) {
            let _ = self.ended.try_send(());
        }
    }
    let fixture = Fixture::open("interrupted-getattr");
    let (entered, started) = mpsc::sync_channel(1);
    let (resume, go) = mpsc::sync_channel(1);
    let (finished, result) = mpsc::sync_channel(1);
    let (ended, gone) = mpsc::sync_channel(1);
    let services = Arc::new(Block {
        entered,
        go: Mutex::new(go),
        finished,
        ended,
    });
    let mut cfg = config();
    cfg.windows_client = true;
    let mut server = Server::start_windows_unc(
        TcpListener::bind(("127.0.0.1", 0)).unwrap(),
        services,
        fixture.mount,
        cfg,
    )
    .unwrap();
    let addr = server.local_addr();
    let root = Client::connect(addr, 501, 20).mnt("/work");
    let mut peer = TcpStream::connect_timeout(&addr, BOUND).unwrap();
    peer.set_write_timeout(Some(BOUND)).unwrap();
    let mut call = Writer::new();
    for field in [19, 0, 2, client::NFS, 3, 1, 1, 20, 0, 0, 501, 20, 0, 0, 0] {
        call.u32(field);
    }
    call.opaque(&root);
    write_record(&mut peer, call.as_bytes()).unwrap();
    started.recv_timeout(BOUND).unwrap();
    assert_eq!(
        server.seal_unc().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    let custody = server.interrupt();
    assert_eq!(
        fixture.db.retained_kernel_mount().unwrap(),
        Some(fixture.mount)
    );
    assert_eq!(result.try_recv(), Err(mpsc::TryRecvError::Empty));
    drop(custody);
    resume.send(()).unwrap();
    assert!(result.recv_timeout(BOUND).unwrap());
    gone.recv_timeout(BOUND).unwrap();
    fixture.finish();
}

#[test]
fn unc_close_can_finish_while_new_idle_peers_displace_old_ones() {
    use std::{collections::VecDeque, io::Read, net::TcpStream, time::Instant};
    let fixture = Fixture::open("unc-turnover");
    let mut server = fixture.unc();
    let address = server.local_addr();
    let bound = Duration::from_secs(4);
    let mut named = Client::connect(address, 501, 20);
    assert!(!named.mnt("/work").is_empty());
    // Keep the named peer idle. Fill the remaining slots and make the
    // acceptor join displaced workers. An observed EOF, rather than a
    // timing assumption, establishes that admission reached eviction.
    let mut idle = VecDeque::new();
    for _ in 1..layerfs_nfs::CONNECTIONS_HELD {
        idle.push_back(TcpStream::connect_timeout(&address, bound).unwrap());
    }
    let (ready, started) = mpsc::sync_channel(1);
    let (stop, closing) = mpsc::sync_channel(1);
    let churn = thread::spawn(move || {
        let limit = Instant::now() + bound;
        for n in 0..64 {
            if closing.try_recv().is_ok() {
                break;
            }
            let left = limit.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "no bounded progress admitting idle peers");
            let incoming = match TcpStream::connect_timeout(&address, left) {
                Ok(peer) => peer,
                Err(error)
                    if n != 0
                        && matches!(
                            error.kind(),
                            io::ErrorKind::ConnectionRefused | io::ErrorKind::ConnectionReset
                        ) =>
                {
                    closing.recv_timeout(bound).unwrap();
                    break;
                }
                Err(error) => panic!("connection {n} failed: {error}"),
            };
            let mut old = idle.pop_front().unwrap();
            old.set_read_timeout(Some(left)).unwrap();
            match old.read(&mut [0]) {
                Ok(0) => {}
                Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {}
                result => panic!("expected idle peer retirement, got {result:?}"),
            }
            idle.push_back(incoming);
            if n == 1 {
                ready.try_send(()).unwrap();
            }
        }
        idle
    });
    started.recv_timeout(bound).unwrap();
    let start = Instant::now();
    server.seal_unc().unwrap();
    let elapsed = start.elapsed();
    let _ = stop.try_send(());
    assert!(elapsed < bound, "late UNC seal: {elapsed:?}");
    assert!(server.mount_replied());
    assert!(!server.serving());
    assert_eq!(server.shutdown().retained, 0);
    assert!(server.joined());
    drop(churn.join().unwrap());
    drop(named);
    fixture.finish();
}
