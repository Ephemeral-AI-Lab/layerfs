//! Acceptance checks for client `Hello` handling in `Dial`: an unreadable
//! `Hello` reply (such as a daemon running another protocol version) yields a
//! readable `Failed` refusal with `layerfs home doctor` as its fix, never raw
//! protocol debug text.
use layerfs_protocol::duplex;
use layerfs_sandbox::route::daemon::channel::pool::Dial;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::Duration;

const CLIENT_PRIVATE: [u8; 32] = [0x11; 32];
const DAEMON_PRIVATE: [u8; 32] = [0x22; 32];
const DAEMON_INSTANCE: [u8; 32] = [0x33; 32];

fn spawn_unreadable_hello_server(reply_bytes: Vec<u8>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming().take(2) {
            let Ok(stream) = stream else { return };
            let payload = reply_bytes.clone();
            std::thread::spawn(move || serve_once(stream, &payload));
        }
    });
    addr
}

fn serve_once(stream: TcpStream, reply_bytes: &[u8]) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let Ok(mut channel) = duplex::accept(
        stream,
        &DAEMON_PRIVATE,
        duplex::public_key(&CLIENT_PRIVATE).unwrap(),
    ) else {
        return;
    };
    if channel.receive.receive().is_ok() {
        let _ = channel.send.send(reply_bytes);
    }
}

fn dial(endpoint: SocketAddr) -> Dial {
    Dial {
        endpoint,
        secret: CLIENT_PRIVATE,
        peer: duplex::public_key(&DAEMON_PRIVATE).unwrap(),
        instance: DAEMON_INSTANCE,
    }
}

fn assert_readable_hello_refusal(refusal: layerfs_protocol::sdk::SdkRefusal, case: &str) {
    assert_eq!(refusal.code, "Failed", "{case}: {refusal:?}");
    assert!(
        refusal.message.contains("another build"),
        "{case}: message should explain build mismatch: {refusal:?}"
    );
    assert!(
        refusal.message.contains("commit and unmount"),
        "{case}: no guidance for existing Workspaces: {refusal:?}"
    );
    assert!(
        !refusal.message.contains("ControlFailure") && !refusal.message.contains("Protocol("),
        "{case}: raw internal error leaked: {refusal:?}"
    );
    assert_eq!(
        refusal.detail.get_text("fix"),
        Some("layerfs home doctor"),
        "{case}: missing doctor fix: {refusal:?}"
    );
}

#[test]
fn incompatible_daemons_get_only_hello() {
    for version in [4, 5] {
        check_hello_only(version);
    }
}

fn check_hello_only(version: u8) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    let peer = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut channel = duplex::accept(
            stream,
            &DAEMON_PRIVATE,
            duplex::public_key(&CLIENT_PRIVATE).unwrap(),
        )
        .unwrap();
        let hello = channel.receive.receive().unwrap();
        assert_eq!(&hello[..5], b"LFSC\x05");
        assert_eq!(hello[13], 7);
        let mut refusal = layerfs_protocol::daemon::Answer {
            id: u64::from_be_bytes(hello[5..13].try_into().unwrap()),
            reply: layerfs_protocol::daemon::Reply::Refused(
                layerfs_protocol::daemon::ControlRefusal {
                    code: layerfs_protocol::daemon::ControlCode::Failed,
                    phase: "hello:version".into(),
                    moved: None,
                    published: None,
                    detail: "different control protocol".into(),
                },
            ),
        }
        .encode()
        .unwrap();
        refusal[4] = version;
        channel.send.send(&refusal).unwrap();
        assert!(channel.receive.receive().is_err());
    });
    let refusal = dial(endpoint).open().err().expect("version skew");
    assert_readable_hello_refusal(refusal, &format!("LFSA v{version}"));
    peer.join().unwrap();
}

#[test]
fn dial_open_and_open_within_return_readable_failed_refusal_for_unreadable_hello() {
    let mut old_magic_hello = b"LFSA\x05".to_vec();
    old_magic_hello.extend_from_slice(&1u64.to_be_bytes());
    old_magic_hello.push(8);
    old_magic_hello.extend_from_slice(&DAEMON_INSTANCE);

    let mut malformed_current_magic = b"LFSA\x06".to_vec();
    malformed_current_magic.extend_from_slice(&1u64.to_be_bytes());
    malformed_current_magic.push(0xfe);

    for (label, bytes) in [
        ("previous-magic-LFSA-v5", old_magic_hello),
        ("malformed-current-reply", malformed_current_magic),
    ] {
        let endpoint = spawn_unreadable_hello_server(bytes);
        let d = dial(endpoint);

        let open_err = d
            .open()
            .err()
            .expect("Dial::open must refuse unreadable Hello");
        assert_readable_hello_refusal(open_err, &format!("{label}/open"));

        let within_err = d
            .open_within(Duration::from_secs(5))
            .err()
            .expect("Dial::open_within must refuse unreadable Hello");
        assert_readable_hello_refusal(within_err, &format!("{label}/open_within"));
    }
}
