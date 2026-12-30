//! Allowlisted diagnostic streaming preserves deadlines and original uncertainty.
use layerfs_home::reply::outcome::refused;
use layerfs_machine::route::{
    diagnostic_connect, read_frame, read_frame_within, write_frame, DiagnosticOperation, Endpoint,
    Hello, MAX_HELLO, PROTOCOL,
};
use layerfs_protocol::sdk::SdkValue;
#[cfg(unix)]
use std::net::{Shutdown, SocketAddr};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::AtomicBool;
#[cfg(unix)]
use std::sync::mpsc;
use std::time::{Duration, Instant};
fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}
fn server(
    delay: Duration,
    events: bool,
    lost: bool,
) -> (Endpoint, std::thread::JoinHandle<String>) {
    serve(move |socket| {
        std::thread::sleep(delay);
        if lost {
            return;
        }
        if events {
            let _ = write_frame(socket, &SdkValue::map([("event", t("observation"))]));
        }
        let _ = write_frame(socket, &SdkValue::map([("value", t("done"))]));
    })
}

fn serve(
    respond: impl FnOnce(&mut TcpStream) + Send + 'static,
) -> (Endpoint, std::thread::JoinHandle<String>) {
    accept(move |socket| {
        let request = read_frame(socket).unwrap().unwrap();
        let op = request.get_text("op").unwrap().to_owned();
        respond(socket);
        op
    })
}

fn accept<T: Send + 'static>(
    receive: impl FnOnce(&mut TcpStream) -> T + Send + 'static,
) -> (Endpoint, std::thread::JoinHandle<T>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let thread = std::thread::spawn(move || {
        let until = Instant::now() + Duration::from_secs(2);
        let mut socket = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < until =>
                {
                    std::thread::sleep(Duration::from_millis(2))
                }
                Err(error) => panic!("bounded diagnostic fixture accept: {error}"),
            }
        };
        socket.set_nonblocking(false).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let hello = read_frame_within(&mut socket, MAX_HELLO).unwrap().unwrap();
        assert_eq!(hello.get_text("secret"), Some("k"));
        write_frame(
            &mut socket,
            &Hello {
                protocol: Some(PROTOCOL),
                bundle: None,
            }
            .to_frame(),
        )
        .unwrap();
        receive(&mut socket)
    });
    (
        Endpoint {
            address,
            secret: "k".into(),
        },
        thread,
    )
}

#[test]
fn disconnect_during_a_large_request_does_not_allow_resend() {
    use std::io::Read;
    let (endpoint, server) = accept(|socket| {
        // Close after consuming some payload but before the entire frame.
        let mut prefix = [0; 4096];
        socket.read_exact(&mut prefix).unwrap();
        assert_eq!(&prefix[4000..], &[7; 96]);
    });
    let args = SdkValue::map([("bytes", SdkValue::Bytes(vec![7; 8 << 20]))]);
    let outcome = layerfs_machine::route::attempt(&endpoint, "store.file", args, &mut |_| {})
        .expect("the request reached the worker");
    assert_eq!(outcome.unwrap_err().code, "Unknown");
    server.join().unwrap();
}

#[test]
fn full_store_audit_can_outlive_hello_deadline_and_stream_bounded_observations() {
    let (endpoint, server) = server(Duration::from_millis(100), true, false);
    let worker = diagnostic_connect(&endpoint, Instant::now() + Duration::from_millis(70)).unwrap();
    let mut events = Vec::new();
    let result = worker
        .diagnose_store(SdkValue::Null, None, &mut |event| {
            events.push(event);
            Ok(())
        })
        .unwrap();
    assert_eq!(result, t("done"));
    assert_eq!(events, vec![t("observation")]);
    assert_eq!(server.join().unwrap(), "store.diagnose");
}
#[test]
fn finite_audit_deadline_and_lost_answer_preserve_unknown_without_resend() {
    for lost in [false, true] {
        let (endpoint, server) = server(Duration::from_millis(100), false, lost);
        let worker =
            diagnostic_connect(&endpoint, Instant::now() + Duration::from_secs(1)).unwrap();
        let result = worker
            .diagnose_store(
                SdkValue::Null,
                Some(Instant::now() + Duration::from_millis(40)),
                &mut |_| Ok(()),
            )
            .unwrap_err();
        assert_eq!(result.code, "Unknown");
        assert_eq!(server.join().unwrap(), "store.diagnose");
    }
}
#[test]
fn sandbox_operation_is_allowlisted_and_event_refusal_is_not_swallowed() {
    let (endpoint, server) = server(Duration::ZERO, true, false);
    let worker = diagnostic_connect(&endpoint, Instant::now() + Duration::from_secs(1)).unwrap();
    let result = worker
        .diagnose(DiagnosticOperation::Sandbox, SdkValue::Null, &mut |_| {
            Err(refused("Cancelled", "explicit cancellation"))
        })
        .unwrap_err();
    assert_eq!(result.code, "Cancelled");
    assert_eq!(server.join().unwrap(), "doctor.sandbox");
}
#[cfg(unix)]
/// The request's send fails (the client's write half is shut down under it):
/// the call answers `Unknown` at once. Its cancel watcher, which waits for the
/// request to go out, is released instead of keeping the join waiting forever.
#[test]
fn verify_whose_request_send_fails_answers_without_waiting_on_its_watcher() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let (client_tx, client_rx) = mpsc::channel();
    let (finished, wait_finished) = mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        let until = Instant::now() + Duration::from_secs(2);
        let mut socket = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < until =>
                {
                    std::thread::sleep(Duration::from_millis(2))
                }
                Err(error) => panic!("bounded diagnostic fixture accept: {error}"),
            }
        };
        socket.set_nonblocking(false).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let hello = read_frame_within(&mut socket, MAX_HELLO).unwrap().unwrap();
        assert_eq!(hello.get_text("secret"), Some("k"));
        write_frame(
            &mut socket,
            &Hello {
                protocol: Some(PROTOCOL),
                bundle: None,
            }
            .to_frame(),
        )
        .unwrap();
        client_tx.send(socket.peer_addr().unwrap()).unwrap();
        // the connection stays open until the client answered
        let _ = wait_finished.recv_timeout(Duration::from_secs(5));
    });
    let endpoint = Endpoint {
        address,
        secret: "k".into(),
    };
    let worker = diagnostic_connect(&endpoint, Instant::now() + Duration::from_secs(1)).unwrap();
    let client = client_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    shut_down_writes(client, address);
    let (answered, answer) = mpsc::channel();
    std::thread::spawn(move || {
        let cancelled = AtomicBool::new(false);
        let _ = answered.send(worker.verify_store(SdkValue::Null, &cancelled, &mut |_| Ok(())));
    });
    let result = answer.recv_timeout(Duration::from_secs(5));
    let _ = finished.send(());
    server.join().unwrap();
    let refusal = result
        .expect("verify_store answers once its request send failed")
        .unwrap_err();
    assert_eq!(refusal.code, "Unknown", "{}", refusal.message);
}

#[cfg(unix)]
/// Shuts down the write half of this process's socket from `local` to `peer`,
/// found among the open descriptors; its peer address stays readable.
fn shut_down_writes(local: SocketAddr, peer: SocketAddr) {
    use std::mem::ManuallyDrop;
    use std::os::fd::FromRawFd;
    for fd in 0..4096 {
        // SAFETY: only open descriptors are wrapped, and never closed here.
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } == -1 {
            continue;
        }
        let socket = ManuallyDrop::new(unsafe { TcpStream::from_raw_fd(fd) });
        if socket.local_addr().ok() == Some(local) && socket.peer_addr().ok() == Some(peer) {
            socket.shutdown(Shutdown::Write).unwrap();
            return;
        }
    }
    panic!("no socket from {local} to {peer}");
}

#[test]
fn verify_sends_one_cancel_after_the_frame_and_reads_the_partial_reply() {
    use std::io::Read;
    for preset in [false, true] {
        let (endpoint, server) = serve(|socket| {
            write_frame(socket, &SdkValue::map([("event", t("working"))])).unwrap();
            let mut byte = [0];
            socket.read_exact(&mut byte).unwrap();
            assert_eq!(byte, [1]);
            write_frame(socket, &SdkValue::map([("value", t("partial"))])).unwrap();
            assert_eq!(socket.read(&mut byte).unwrap(), 0);
        });
        let flag = AtomicBool::new(preset);
        let worker =
            diagnostic_connect(&endpoint, Instant::now() + Duration::from_secs(2)).unwrap();
        let reply = worker
            .verify_store(SdkValue::Null, &flag, &mut |event| {
                assert_eq!(event, t("working"));
                flag.store(true, std::sync::atomic::Ordering::Relaxed);
                Ok(())
            })
            .unwrap();
        assert_eq!(reply, t("partial"));
        assert_eq!(server.join().unwrap(), "store.diagnose");
    }
}

#[test]
fn verify_releases_the_watcher_when_the_event_handler_unwinds() {
    let (endpoint, server) = server(Duration::ZERO, true, false);
    let worker = diagnostic_connect(&endpoint, Instant::now() + Duration::from_secs(2)).unwrap();
    let mut observed = false;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = worker.verify_store(SdkValue::Null, &AtomicBool::new(false), &mut |_| {
            observed = true;
            panic!("fixture event handler");
        });
    }));
    assert!(observed && result.is_err());
    assert_eq!(server.join().unwrap(), "store.diagnose");
}
