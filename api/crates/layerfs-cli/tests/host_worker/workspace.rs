#![cfg(all(feature = "machine", any(target_os = "macos", target_os = "linux")))]

use crate::fixture::Fixture;
use crate::proof;
use layerfs_api::worker::{
    self, read_frame, write_frame, HostHello, HOST_MAX_REPLY, HOST_PROTOCOL,
};
use layerfs_protocol::sdk::SdkValue;
use std::io::{self, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

fn t(value: &str) -> SdkValue {
    SdkValue::text(value)
}

fn dial_ws(home: &Fixture) -> (UnixStream, SdkValue) {
    let end = Instant::now() + Duration::from_secs(5);
    let mut stream = loop {
        match UnixStream::connect(&home.paths.workspace) {
            Ok(stream) => break stream,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                assert!(Instant::now() < end, "ws.sock did not open: {error}");
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("ws.sock connect failed: {error}"),
        }
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let hello = read_frame(&mut stream).unwrap().expect("ws.sock hello");
    assert!(hello.get_bool("ready"));
    assert_eq!(hello.get_text("kind"), Some("host"));
    assert_eq!(hello.get_int("protocol"), Some(HOST_PROTOCOL));
    assert_eq!(HOST_PROTOCOL, 3);
    assert_eq!(hello.get_text("home_id"), Some(home.paths.home_id.as_str()));
    (stream, hello)
}

#[test]
fn ws_sock_hello_checks_generation_and_rejects_unknown_ops_with_guest_framing() {
    let home = proof::create();
    let mut worker = home.start();
    let (mut stream, hello) = dial_ws(&home);
    let generation = hello.get_text("generation").unwrap().to_owned();

    // Wrong generation is refused before dispatch.
    let bad_gen = SdkValue::map([
        ("op", t("sandbox.host")),
        ("generation", t("00000000000000000000000000000000")),
        ("args", SdkValue::Null),
    ]);
    write_frame(&mut stream, &bad_gen).unwrap();
    let reply = read_frame(&mut stream).unwrap().unwrap();
    assert_eq!(
        reply.get("refused").and_then(|r| r.get_text("code")),
        Some("Unavailable")
    );

    // Unsupported op on ws.sock is refused cleanly.
    let (mut stream, _) = dial_ws(&home);
    let bad_op = SdkValue::map([
        ("op", t("store.call")),
        ("generation", t(&generation)),
        ("args", SdkValue::Null),
    ]);
    write_frame(&mut stream, &bad_op).unwrap();
    let reply = read_frame(&mut stream).unwrap().unwrap();
    assert_eq!(
        reply.get("refused").and_then(|r| r.get_text("code")),
        Some("Unsupported")
    );

    // Valid ws.sock request for a missing Sandbox returns its own refusal, never Unavailable/Unknown.
    let (mut stream, _) = dial_ws(&home);
    let ping_like = SdkValue::map([
        ("op", t("sandbox.host")),
        ("generation", t(&generation)),
        (
            "args",
            SdkValue::map([
                ("op", t("sandbox.list_workspaces")),
                ("store", t("")),
                ("project", t("")),
                ("store_record", SdkValue::Null),
                ("project_record", SdkValue::Null),
                ("deploy", SdkValue::map([])),
                ("args", SdkValue::map([("sandbox", t("host"))])),
            ]),
        ),
    ]);
    write_frame(&mut stream, &ping_like).unwrap();
    let reply = read_frame(&mut stream).unwrap().unwrap();
    assert!(
        reply.get("refused").is_some(),
        "expected refusal: {reply:?}"
    );

    home.drain();
    assert!(worker.wait(Duration::from_secs(5)).success());
    assert!(!home.paths.workspace.exists());
}

#[test]
fn ws_sock_carries_payloads_past_host_max_reply_and_streams_events() {
    let home = Fixture::new();
    let hello = HostHello::own(&home.paths).unwrap();
    let guard = home.paths.try_hold().unwrap().unwrap();
    let listener = home.paths.bind_workspace(&guard).unwrap();
    // 1.0 MiB stdout + 0.6 MiB stderr + 4.0 MiB spilled binary attachment (> HOST_MAX_REPLY).
    let expected_stdout = "a".repeat(1024 * 1024);
    let expected_stderr = "b".repeat(600 * 1024);
    let expected_raw = vec![0x5au8; 4 * 1024 * 1024];
    let payload_len = expected_stdout.len() + expected_stderr.len();
    assert!(payload_len > HOST_MAX_REPLY);

    let stdout_s = expected_stdout.clone();
    let stderr_s = expected_stderr.clone();
    let raw_s = expected_raw.clone();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        worker::host_check_peer(&stream).unwrap();
        write_frame(&mut stream, &hello.to_frame()).unwrap();
        let req = read_frame(&mut stream).unwrap().unwrap();
        assert_eq!(req.get_text("op"), Some("sandbox.host"));
        write_frame(
            &mut stream,
            &SdkValue::map([(
                "event",
                SdkValue::map([("phase", t("start")), ("exec", t("exec-0123456789abcdef"))]),
            )]),
        )
        .unwrap();
        let value = SdkValue::map([
            ("exit_code", SdkValue::Int(3)),
            ("stdout", t(&stdout_s)),
            ("stderr", t(&stderr_s)),
            ("raw", SdkValue::Bytes(raw_s)),
        ]);
        write_frame(&mut stream, &SdkValue::map([("value", value)])).unwrap();
    });

    let mut seen_events = Vec::new();
    let answer = home
        .paths
        .call_workspace("sandbox.host", SdkValue::map([]), &mut |event| {
            seen_events.push(event)
        })
        .expect("reached mock ws.sock")
        .expect("answer ok");
    server.join().unwrap();
    assert_eq!(seen_events.len(), 1);
    assert_eq!(seen_events[0].get_text("phase"), Some("start"));
    assert_eq!(answer.get_int("exit_code"), Some(3));
    assert_eq!(answer.get_text("stdout"), Some(expected_stdout.as_str()));
    assert_eq!(answer.get_text("stderr"), Some(expected_stderr.as_str()));
    assert_eq!(
        answer.get("raw"),
        Some(&SdkValue::Bytes(expected_raw)),
        "raw attachment must round-trip byte-identically"
    );
    home.paths.remove_endpoints(&guard).unwrap();
}

#[test]
fn ws_sock_post_send_eof_is_unknown_and_pre_hello_eof_is_unreached() {
    let home = Fixture::new();
    let guard = home.paths.try_hold().unwrap().unwrap();
    let listener = home.paths.bind_workspace(&guard).unwrap();
    let hello = HostHello::own(&home.paths).unwrap();
    let server = std::thread::spawn(move || {
        // First connection: close before hello -> Unreached.
        let (stream, _) = listener.accept().unwrap();
        drop(stream);
        // Second connection: send hello, read request, drop before reply -> Unknown.
        let (mut stream, _) = listener.accept().unwrap();
        write_frame(&mut stream, &hello.to_frame()).unwrap();
        let _ = read_frame(&mut stream).unwrap();
        let _ = stream.write_all(&[0, 0, 0, 5, b'{']);
    });

    let err = home
        .paths
        .call_workspace("sandbox.host", SdkValue::map([]), &mut |_| {})
        .unwrap_err();
    assert_eq!(err.0.code, "Unavailable");

    let outcome = home
        .paths
        .call_workspace("sandbox.host", SdkValue::map([]), &mut |_| {})
        .expect("request was sent");
    assert_eq!(outcome.unwrap_err().code, "Unknown");
    server.join().unwrap();
    home.paths.remove_endpoints(&guard).unwrap();
}

#[test]
fn ws_sock_does_not_occupy_store_pool_with_20_concurrent_requests() {
    let home = proof::create();
    let mut worker = home.start();
    home.ping();
    // Warm the Store slot first (verifies Store + ws.sock coexistence).
    proof::assert_reads(proof::spawn_reads(&home, 1, false));
    assert_eq!(home.ping().get_int("stores"), Some(1));

    // Open 20 concurrent ws.sock connections that stay admitted without sending
    // their request body yet (holds 20 host-ws-request threads simultaneously).
    let n = 20;
    let barrier = Arc::new(Barrier::new(n + 1));
    let mut handles = Vec::new();
    for _ in 0..n {
        let path = home.paths.workspace.clone();
        let b = barrier.clone();
        handles.push(std::thread::spawn(move || {
            let mut stream = UnixStream::connect(&path).unwrap();
            let hello = read_frame(&mut stream).unwrap().unwrap();
            assert!(hello.get_bool("ready"));
            b.wait();
            drop(stream);
        }));
    }
    proof::wait_for("20 concurrent ws.sock connections", || {
        (home.ping().get_int("workspace") == Some(n as i64)).then_some(())
    });
    let ping = home.ping();
    assert_eq!(ping.get_int("ordinary"), Some(0));
    assert_eq!(ping.get_int("workspace"), Some(n as i64));
    // Store calls on worker.sock complete immediately while 20 ws.sock threads are occupied.
    let started = Instant::now();
    proof::assert_reads(proof::spawn_reads(&home, 1, false));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "Store read stalled behind ws.sock connections: {:?}",
        started.elapsed()
    );
    barrier.wait();
    for handle in handles {
        handle.join().unwrap();
    }
    proof::wait_for("ws.sock connections drained", || {
        (home.ping().get_int("workspace") == Some(0)).then_some(())
    });
    // Ensure worker shuts down cleanly.
    home.drain();
    assert!(worker.wait(Duration::from_secs(5)).success());
}

#[test]
fn store_and_workspace_share_one_route_host_slot_in_both_orders() {
    // Order A: Store call opens Route::Host slot first, then Workspace holds it.
    let home = proof::create();
    {
        let _store_res = layerfs_store::admin::open::host::run_host(
            &home.paths.home,
            "shop",
            "api",
            "file.stat",
            SdkValue::map([("branch", t("main")), ("path", t("/hello"))]),
        )
        .expect("store call opens Route::Host");
        let _ws = layerfs_store::admin::open::host::hold_host_running(&home.paths.home, "shop")
            .expect("workspace call reuses Route::Host after store call");
        let _store_res2 = layerfs_store::admin::open::host::run_host(
            &home.paths.home,
            "shop",
            "api",
            "file.stat",
            SdkValue::map([("branch", t("main")), ("path", t("/hello"))]),
        )
        .expect("store call reuses Route::Host while workspace holds it");
        assert!(proof::lease_file(&home, std::process::id() as i64).exists());
        let lease_text =
            std::fs::read_to_string(proof::lease_file(&home, std::process::id() as i64)).unwrap();
        assert!(
            lease_text.trim_end().ends_with("host-worker"),
            "{lease_text:?}"
        );
    }
    let _ = layerfs_store::admin::open::host::close_host(&home.paths.home, "shop", |_| Ok(()))
        .expect("close_host succeeds once both release");
    assert!(!proof::lease_file(&home, std::process::id() as i64).exists());

    // Order B: Workspace holds Route::Host slot first, then Store call reuses it.
    let home_b = proof::create();
    {
        let _ws = layerfs_store::admin::open::host::hold_host_running(&home_b.paths.home, "shop")
            .expect("workspace opens Route::Host first");
        let _store_res = layerfs_store::admin::open::host::run_host(
            &home_b.paths.home,
            "shop",
            "api",
            "file.stat",
            SdkValue::map([("branch", t("main")), ("path", t("/hello"))]),
        )
        .expect("store call reuses Route::Host opened by workspace");
    }
    let _ = layerfs_store::admin::open::host::close_host(&home_b.paths.home, "shop", |_| Ok(()))
        .expect("close_host succeeds for order B");
}
