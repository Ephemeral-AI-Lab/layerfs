//! A Hello that meets EOF with no answer (an earlier-build daemon closing on
//! another control protocol) is a readable `Failed` with the doctor fix, not
//! `Busy`, and never a raw channel error.
use layerfs_protocol::duplex;
use layerfs_protocol::sdk::SdkRefusal;
use layerfs_sandbox::route::daemon::channel::pool::{Dial, Heard};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::Duration;

const CLIENT_PRIVATE: [u8; 32] = [0x11; 32];
const DAEMON_PRIVATE: [u8; 32] = [0x22; 32];
const DAEMON_INSTANCE: [u8; 32] = [0x33; 32];

fn closing_after_hello() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            std::thread::spawn(move || close_once(stream));
        }
    });
    endpoint
}

fn close_once(stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let Ok(mut channel) = duplex::accept(
        stream,
        &DAEMON_PRIVATE,
        duplex::public_key(&CLIENT_PRIVATE).unwrap(),
    ) else {
        return;
    };
    let _ = channel.receive.receive();
}

fn dial(endpoint: SocketAddr) -> Dial {
    Dial {
        endpoint,
        secret: CLIENT_PRIVATE,
        peer: duplex::public_key(&DAEMON_PRIVATE).unwrap(),
        instance: DAEMON_INSTANCE,
    }
}

fn assert_failed_with_doctor(refusal: SdkRefusal, case: &str) {
    assert_eq!(refusal.code, "Failed", "{case}: {refusal:?}");
    assert!(
        refusal.message.contains("another build"),
        "{case}: {refusal:?}"
    );
    assert!(
        !refusal.message.contains("UnexpectedEof")
            && !refusal.message.contains("Channel(")
            && !refusal.message.contains("Busy")
            && !refusal.message.contains("retry"),
        "{case}: {refusal:?}"
    );
    assert_eq!(
        refusal.detail.get_text("fix"),
        Some("layerfs home doctor"),
        "{case}: {refusal:?}"
    );
}

#[test]
fn hello_eof_is_failed_with_doctor_fix_not_busy() {
    let endpoint = closing_after_hello();
    let dial = dial(endpoint);
    let (heard, kept) = dial.hello_kept(Duration::from_secs(5));
    assert!(matches!(heard, Heard::Unreadable), "{heard:?}");
    assert!(kept.is_none());

    let refused = dial
        .open()
        .err()
        .expect("Dial::open refuses a Hello closed with EOF");
    assert_failed_with_doctor(refused, "open");

    let refused = dial
        .open_within(Duration::from_secs(5))
        .err()
        .expect("Dial::open_within refuses a Hello closed with EOF");
    assert_failed_with_doctor(refused, "open_within");
}
