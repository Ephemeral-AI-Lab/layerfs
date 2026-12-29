//! A mismatched Hello gets a current-format refusal before the close.
//! The previous client needs the version mismatch to diagnose another build.
#![cfg(any(target_os = "linux", target_os = "macos"))]

#[allow(dead_code)]
#[path = "support/install/host.rs"]
mod host;
#[allow(dead_code)]
#[path = "support/install/daemon_process.rs"]
mod lifetime;

use layerfs_protocol::daemon::{
    Answer, Call, ControlCode, DaemonPhase, HelloRequest, Reply, Request,
};
use layerfs_protocol::duplex;
use std::net::TcpStream;
use std::time::Duration;

fn connect(address: std::net::SocketAddr) -> duplex::Connection {
    let stream = TcpStream::connect_timeout(&address, Duration::from_secs(5)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    duplex::initiate(
        stream,
        &lifetime::CLIENT_PRIVATE,
        duplex::public_key(&lifetime::SERVER_PRIVATE).unwrap(),
    )
    .unwrap()
}

// The previous client's first Dial::hello_kept call and the corresponding
// answer in LFSA v4, unreadable to its LFSA v3 decoder. Keep the exchange
// independent of the current encoder and decoder.
const OLD_HELLO: &[u8] = b"LFSC\x02\0\0\0\0\0\0\0\x01\x07\x01\
        \x03\x03\x03\x03\x03\x03\x03\x03\x03\x03\x03\x03\x03\x03\x03\x03\
        \x03\x03\x03\x03\x03\x03\x03\x03\x03\x03\x03\x03\x03\x03\x03\x03\0";
const VERSION_REFUSAL: &[u8] = b"LFSA\x04\0\0\0\0\0\0\0\x01\x07\x06\0\x0dhello:version\0\0\0\x46\
        this daemon runs another LayerFS build, whose control protocol differs";

#[test]
fn daemon_sends_hello_version_refusal_before_closing_on_mismatched_version() {
    let dir = lifetime::directory("hello-version");
    let setup = lifetime::ready_setup(&dir, "hello-version");
    let command = lifetime::command(&dir, &setup, &[], false);
    let launched = lifetime::started(command, dir, true);
    let address = launched.address.expect("daemon listening address");

    {
        let mut previous = connect(address);
        previous.send.send(OLD_HELLO).unwrap();
        assert_eq!(previous.receive.receive().unwrap(), VERSION_REFUSAL);
        assert!(previous.receive.receive().is_err());
    }

    for (version_byte, id) in [(1u8, 77u64), (2u8, 78u64), (9u8, 88u64)] {
        let mut conn = connect(address);
        let mut frame = Call {
            id,
            request: Request::Hello(HelloRequest {
                expected_instance: None,
                wait_for_store: false,
            }),
        }
        .encode()
        .unwrap();
        frame[4] = version_byte;

        conn.send.send(&frame).unwrap();
        let reply_bytes = conn
            .receive
            .receive()
            .expect("daemon must send a readable refusal before closing");
        let answer = Answer::decode(reply_bytes).unwrap();
        assert_eq!(answer.id, id);
        let Reply::Refused(refusal) = answer.reply else {
            panic!(
                "expected Reply::Refused for version {version_byte}, got {:?}",
                answer.reply
            );
        };
        assert_eq!(refusal.code, ControlCode::Failed);
        assert_eq!(refusal.phase, "hello:version");
        assert!(
            refusal.detail.contains("another LayerFS build") || refusal.detail.contains("protocol"),
            "unexpected detail for version {version_byte}: {:?}",
            refusal.detail
        );
        assert!(
            conn.receive.receive().is_err(),
            "daemon must close the connection after sending hello:version refusal"
        );
    }

    // The daemon remains healthy and serves a current-version Hello cleanly.
    let mut healthy = connect(address);
    let hello = Call {
        id: 99,
        request: Request::Hello(HelloRequest {
            expected_instance: None,
            wait_for_store: false,
        }),
    };
    healthy.send.send(&hello.encode().unwrap()).unwrap();
    let answer = Answer::decode(healthy.receive.receive().unwrap()).unwrap();
    assert_eq!(answer.id, 99);
    match answer.reply {
        Reply::Hello(status) => assert_eq!(status.phase, DaemonPhase::ControlReady),
        other => panic!("expected Hello ControlReady, got {other:?}"),
    }
    let end = Call {
        id: 100,
        request: Request::EndSession,
    };
    healthy.send.send(&end.encode().unwrap()).unwrap();
    let _ = healthy.receive.receive();
    drop(launched);
}
