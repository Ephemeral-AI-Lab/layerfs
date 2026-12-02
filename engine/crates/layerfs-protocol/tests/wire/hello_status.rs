//! The Hello answer's trailing `store_session` byte (layerfs-project#227
//! D11): every value round-trips, an older daemon's answer (which ends
//! before the byte) reads as `Unknown`, and an unknown byte is refused.
use layerfs_protocol::daemon::{Answer, DaemonPhase, DaemonStatus, Reply, StoreSession};

const ALL: [StoreSession; 6] = [
    StoreSession::Unknown,
    StoreSession::NotOpen,
    StoreSession::Open,
    StoreSession::Quarantined,
    StoreSession::Uncertain,
    StoreSession::Stale,
];

fn status(store_session: StoreSession) -> DaemonStatus {
    DaemonStatus {
        instance: [9; 32],
        phase: DaemonPhase::ControlReady,
        overlay_sqlite: Some("3.50.4".into()),
        store_sqlite: Some("postgresql/17.6".into()),
        store_session,
    }
}
fn answer(store_session: StoreSession) -> Answer {
    Answer {
        id: 5,
        reply: Reply::Hello(status(store_session)),
    }
}
/// The answer as written before the field existed, byte by byte: magic,
/// correlation, tag 8, instance, phase, the two version blobs.
fn older_daemon(phase: u8, versions: [&str; 2]) -> Vec<u8> {
    let mut bytes = b"LFSA\x02".to_vec();
    bytes.extend_from_slice(&5u64.to_be_bytes());
    bytes.push(8);
    bytes.extend_from_slice(&[9; 32]);
    bytes.push(phase);
    for text in versions {
        bytes.extend_from_slice(&(text.len() as u16).to_be_bytes());
        bytes.extend_from_slice(text.as_bytes());
    }
    bytes
}
fn older_daemon_bytes() -> Vec<u8> {
    older_daemon(4, ["3.50.4", "postgresql/17.6"])
}

#[test]
fn every_store_session_round_trips_as_one_trailing_byte() {
    let older = older_daemon_bytes();
    for (byte, session) in ALL.into_iter().enumerate() {
        let bytes = answer(session).encode().unwrap();
        assert_eq!(bytes[..older.len()], older[..], "{session:?}");
        assert_eq!(bytes.len(), older.len() + 1, "{session:?}");
        assert_eq!(usize::from(bytes[older.len()]), byte, "{session:?}");
        assert_eq!(Answer::decode(&bytes).unwrap(), answer(session));
    }
}

#[test]
fn an_older_daemons_answer_reads_as_unknown() {
    let decoded = Answer::decode(&older_daemon_bytes()).unwrap();
    assert_eq!(decoded, answer(StoreSession::Unknown));
    match Answer::decode(&older_daemon(1, ["", ""])).unwrap().reply {
        Reply::Hello(status) => {
            assert_eq!(status.phase, DaemonPhase::InstallPending);
            assert_eq!(status.store_session, StoreSession::Unknown);
        }
        other => panic!("unexpected reply {other:?}"),
    }
}

#[test]
fn an_unknown_store_session_byte_or_a_second_trailing_byte_is_refused() {
    let older = older_daemon_bytes();
    for bad in [6u8, 7, 0x80, 0xff] {
        let mut bytes = older.clone();
        bytes.push(bad);
        assert_eq!(
            Answer::decode(&bytes).unwrap_err().0,
            "daemon store session",
            "{bad}"
        );
    }
    let mut extra = answer(StoreSession::Open).encode().unwrap();
    extra.push(2);
    assert!(Answer::decode(&extra).is_err());
}
