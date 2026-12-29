#![cfg(any(target_os = "macos", target_os = "linux"))]
use layerfs_home::disk;
use layerfs_home::record::token::random;
use layerfs_machine::route::{
    host_check_peer, read_host_frame, write_host_frame, HostHello, HostPaths, ATTACHED,
    CALL_HELLO_WAIT, HOST_MAX_REQUEST, MAX_HELLO, READY_WAIT, STREAM_KEEPALIVE, STREAM_WAIT,
};
use layerfs_protocol::sdk::{hex, SdkValue};
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(3);

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let folder = PathBuf::from("/tmp").join(format!("lfw-{}", hex(&random().unwrap()[..8])));
        fs::DirBuilder::new().mode(0o700).create(&folder).unwrap();
        disk::open(&folder).unwrap();
        disk::private_dir(&disk::paths::machine_dir(
            &folder,
            layerfs_home::names::HOST_MACHINE,
        ))
        .unwrap();
        Self(folder)
    }

    fn paths(&self) -> HostPaths {
        HostPaths::new(&self.0).unwrap()
    }
}

/// The waits that tests elsewhere shorten, as they are shipped. A call
/// waits for its hello three times as long as a start does.
#[test]
fn the_shipped_waits_of_the_host_route() {
    let seconds = [READY_WAIT, CALL_HELLO_WAIT, STREAM_WAIT, STREAM_KEEPALIVE].map(|w| w.as_secs());
    assert_eq!(seconds, [10, 30, 30, 10]);
    assert_eq!(CALL_HELLO_WAIT, READY_WAIT * 3);
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn accept(listener: &UnixListener) -> UnixStream {
    listener.set_nonblocking(true).unwrap();
    let end = Instant::now() + DEADLINE;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                return stream;
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < end => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("accept: {error}"),
        }
    }
}

#[test]
fn aliases_share_lifetime_lock_and_existing_only_does_not_start() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let alias = fixture.0.join("alias");
    std::os::unix::fs::symlink(&fixture.0, &alias).unwrap();
    let other_paths = HostPaths::new(&alias).unwrap();
    assert_eq!(paths.home, other_paths.home);
    assert_eq!(paths.control, other_paths.control);
    assert!(paths
        .call_existing(true, "ping", SdkValue::Null)
        .unwrap()
        .is_none());
    assert!(!disk::paths::host_worker_startup_lock(&paths.home).exists());

    let guard = paths.try_hold().unwrap().unwrap();
    assert!(other_paths.try_hold().unwrap().is_none());
    let listener = paths.bind(true, &guard).unwrap();
    let mode = fs::symlink_metadata(&paths.control)
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    drop(listener);
    paths.remove_endpoints(&guard).unwrap();
    drop(guard);
    assert!(other_paths.try_hold().unwrap().is_some());
}

#[test]
fn mismatched_hello_refuses_before_request_bytes() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let guard = paths.try_hold().unwrap().unwrap();
    let listener = paths.bind(true, &guard).unwrap();
    let mut hello = HostHello::own(&paths).unwrap();
    hello.build = "other executable".to_owned();
    let server = std::thread::spawn(move || {
        let mut stream = accept(&listener);
        host_check_peer(&stream).unwrap();
        let end = Instant::now() + DEADLINE;
        write_host_frame(&stream, &hello.to_frame(), MAX_HELLO, end).unwrap();
        stream.set_read_timeout(Some(DEADLINE)).unwrap();
        assert_eq!(stream.read(&mut [0; 1]).unwrap(), 0);
    });
    let error = paths
        .call_existing(true, "ping", SdkValue::Null)
        .unwrap_err();
    assert_eq!(error.code, "Unavailable");
    assert!(error.detail.get("worker").is_some());
    server.join().unwrap();
    paths.remove_endpoints(&guard).unwrap();
}

#[test]
fn reply_loss_after_send_carries_request_id() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let guard = paths.try_hold().unwrap().unwrap();
    let listener = paths.bind(true, &guard).unwrap();
    let hello = HostHello::own(&paths).unwrap();
    let server = std::thread::spawn(move || {
        let stream = accept(&listener);
        host_check_peer(&stream).unwrap();
        let end = Instant::now() + DEADLINE;
        write_host_frame(&stream, &hello.to_frame(), MAX_HELLO, end).unwrap();
        let request = read_host_frame(&stream, HOST_MAX_REQUEST, Some(end))
            .unwrap()
            .unwrap();
        assert_eq!(
            request.get_text("generation"),
            Some(hello.generation.as_str())
        );
        assert_eq!(request.get_text("op"), Some("ping"));
        request.get_text("request_id").unwrap().to_owned()
    });
    let error = paths
        .call_existing(true, "ping", SdkValue::Null)
        .unwrap_err();
    assert_eq!(error.code, "Unknown");
    let request_id = server.join().unwrap();
    assert_eq!(
        error.detail.get_text("request_id"),
        Some(request_id.as_str())
    );
    paths.remove_endpoints(&guard).unwrap();
}

/// A hard link to the executable moves its ctime and nothing else: on Linux
/// a worker started before it still greets its callers as their own build,
/// so the request goes out (#1210).
#[cfg(target_os = "linux")]
#[test]
fn a_hard_link_to_the_executable_keeps_the_build() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let guard = paths.try_hold().unwrap().unwrap();
    let listener = paths.bind(true, &guard).unwrap();
    let hello = HostHello::own(&paths).unwrap();
    let executable = std::env::current_exe().unwrap();
    let ctime = |path: &std::path::Path| {
        use std::os::unix::fs::MetadataExt;
        let metadata = fs::metadata(path).unwrap();
        (metadata.ctime(), metadata.ctime_nsec())
    };
    let before = ctime(&executable);
    // past the filesystem's timestamp granularity, so the link moves it:
    // past a whole second where its times carry no nanoseconds (1 s
    // timestamps), else a few clock ticks
    let coarse = before.1 == 0;
    std::thread::sleep(Duration::from_millis(if coarse { 1_100 } else { 20 }));
    let link =
        executable.with_file_name(format!("host-client-link-{}", hex(&random().unwrap()[..8])));
    fs::hard_link(&executable, &link).unwrap();
    let moved = ctime(&executable) != before;
    fs::remove_file(&link).unwrap();
    assert!(moved, "the hard link did not move the executable's ctime");
    let server = std::thread::spawn(move || {
        let stream = accept(&listener);
        host_check_peer(&stream).unwrap();
        let end = Instant::now() + DEADLINE;
        write_host_frame(&stream, &hello.to_frame(), MAX_HELLO, end).unwrap();
        read_host_frame(&stream, HOST_MAX_REQUEST, Some(end))
            .unwrap()
            .map(|request| request.get_text("op").map(str::to_owned))
    });
    let error = paths
        .call_existing(true, "ping", SdkValue::Null)
        .unwrap_err();
    // the request was sent and its answer lost, not refused at the hello
    assert_eq!(error.code, "Unknown", "{error:?}");
    assert_eq!(server.join().unwrap(), Some(Some("ping".to_owned())));
    paths.remove_endpoints(&guard).unwrap();
}

#[test]
fn host_rejects_overlength_and_attachment_headers_without_reading_a_body() {
    for (header, code) in [
        (HOST_MAX_REQUEST as u32 + 1, "TooLarge"),
        (ATTACHED, "InvalidInput"),
    ] {
        let (mut sender, receiver) = UnixStream::pair().unwrap();
        sender.write_all(&header.to_be_bytes()).unwrap();
        let refusal = read_host_frame(&receiver, HOST_MAX_REQUEST, Some(Instant::now() + DEADLINE))
            .unwrap_err();
        assert_eq!(refusal.code, code);
    }
}

#[test]
fn cleanup_refuses_a_replaced_native_machine_directory() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let native = disk::paths::machine_dir(&paths.home, layerfs_home::names::HOST_MACHINE);
    let old = paths.try_hold().unwrap().unwrap();
    let old_socket = paths.bind(true, &old).unwrap();

    fs::rename(&native, native.with_file_name("old-native")).unwrap();
    disk::private_dir(&native).unwrap();
    let replacement = paths.try_hold().unwrap().unwrap();
    let new_socket = paths.bind(true, &replacement).unwrap();

    drop(old_socket);
    assert!(paths.remove_endpoints(&old).is_err());
    assert!(paths.control.exists());
    drop(new_socket);
    paths.remove_endpoints(&replacement).unwrap();
}

#[test]
fn buffered_frame_survives_peer_close() {
    let reply = SdkValue::map([("ok", SdkValue::text("completed"))]);
    for end in [Some(Instant::now() + DEADLINE), None] {
        let (sender, receiver) = UnixStream::pair().unwrap();
        write_host_frame(&sender, &reply, MAX_HELLO, Instant::now() + DEADLINE).unwrap();
        drop(sender);
        let received = read_host_frame(&receiver, MAX_HELLO, end).unwrap();
        assert_eq!(received, Some(reply.clone()));
    }
}

#[test]
fn host_fit_matches_printed_envelope_at_both_limits() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let op = "store.close";
    let zeros = "0".repeat(32);
    let args = |n| {
        SdkValue::map([
            ("generation", SdkValue::text(&zeros)),
            ("min", SdkValue::Int(i64::MIN)),
            ("zero", SdkValue::Int(0)),
            ("max", SdkValue::Int(i64::MAX)),
            ("escape", SdkValue::text("\n\"\t\\\u{0001}")),
            ("binary", SdkValue::Bytes(vec![0xff, 0, 1, 2])),
            ("padding", SdkValue::text("x".repeat(n))),
        ])
    };
    let envelope = SdkValue::map([
        ("op", SdkValue::text(op)),
        ("args", args(0)),
        ("generation", SdkValue::text(&zeros)),
        ("request_id", SdkValue::text(&zeros)),
        ("trace_step", SdkValue::Bool(false)),
    ]);
    let base = layerfs_home::json::print(&envelope).len();
    for limit in [MAX_HELLO, HOST_MAX_REQUEST] {
        for size in [limit - 1, limit, limit + 1] {
            let value = args(size - base);
            assert_eq!(paths.request_fits(op, &value), size <= HOST_MAX_REQUEST);
            let result = paths.call_existing(limit == MAX_HELLO, op, value);
            if size <= limit {
                assert!(result.unwrap().is_none());
            } else {
                assert_eq!(result.unwrap_err().code, "TooLarge");
            }
        }
    }
}

#[test]
fn management_rejects_oversize_before_dialing() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let refusal = paths
        .call_existing(true, "store.close", SdkValue::text("x".repeat(MAX_HELLO)))
        .unwrap_err();
    assert_eq!(refusal.code, "TooLarge");
    assert!(!paths.control.exists());
}

#[test]
fn incomplete_header_obeys_the_transfer_deadline() {
    let (mut sender, receiver) = UnixStream::pair().unwrap();
    sender.write_all(&[0]).unwrap();
    let end = Instant::now() + Duration::from_millis(30);
    let refusal = read_host_frame(&receiver, MAX_HELLO, Some(end)).unwrap_err();
    assert_eq!(refusal.code, "Unavailable");
    assert!(Instant::now() >= end);
}

/// An ordinary call that finds a socket not private yet while a worker
/// holds the lifetime lock (a starting worker, or one exiting) has no ready
/// worker: it goes direct at once (#833), sends nothing, starts nothing and
/// leaves no start failure behind.
#[test]
fn a_worker_not_ready_routes_the_call_direct_with_nothing_sent() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let guard = paths.try_hold().unwrap().unwrap();
    let listener = paths.bind(false, &guard).unwrap();
    // between bind and chmod, as a starting worker is
    fs::set_permissions(&paths.socket, fs::Permissions::from_mode(0o755)).unwrap();
    let began = Instant::now();
    let routed = paths.call("ping", SdkValue::map([]));
    assert!(routed.is_none(), "{routed:?}");
    assert!(began.elapsed() < DEADLINE, "{:?}", began.elapsed());
    // nothing dialled the socket
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().map(|_| ()).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    // the lifetime lock still has its one owner, and no start failed
    assert!(paths.try_hold().unwrap().is_none());
    assert!(layerfs_machine::route::start_failure(&fixture.0).is_none());
    paths.remove_endpoints(&guard).unwrap();
}
