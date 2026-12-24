//! The Hello answer's trailing fields: the `store_session` byte
//! (layerfs-project#227 D11), every value of which round-trips and an
//! unknown one is refused, then the build the daemon runs (one-root §3.4):
//! its stamp and the sha256 of its executable, which round-trip. An answer
//! without either (an earlier build's) or with a build of another shape is
//! refused, as an unreadable answer.
use layerfs_protocol::daemon::{
    Answer, DaemonBuild, DaemonPhase, DaemonStatus, Reply, StoreSession,
};

const ALL: [StoreSession; 6] = [
    StoreSession::Unknown,
    StoreSession::NotOpen,
    StoreSession::Open,
    StoreSession::Quarantined,
    StoreSession::Uncertain,
    StoreSession::Stale,
];

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

fn build() -> DaemonBuild {
    DaemonBuild {
        stamp: format!("{COMMIT}:clean"),
        sha256: std::array::from_fn(|i| i as u8),
    }
}

fn status(store_session: StoreSession) -> DaemonStatus {
    DaemonStatus {
        instance: [9; 32],
        phase: DaemonPhase::ControlReady,
        overlay_sqlite: Some("3.50.4".into()),
        store_sqlite: Some("postgresql/17.6".into()),
        store_session,
        build: build(),
    }
}
fn answer(store_session: StoreSession) -> Answer {
    Answer {
        id: 5,
        reply: Reply::Hello(status(store_session)),
    }
}
/// The answer up to the trailing fields, byte by byte: magic, correlation,
/// tag 8, instance, phase, the two version blobs.
fn before_trailing(phase: u8, versions: [&str; 2]) -> Vec<u8> {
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
fn head() -> Vec<u8> {
    before_trailing(4, ["3.50.4", "postgresql/17.6"])
}
/// A blob as the wire writes it: its length, then its bytes.
fn blob(text: &str) -> Vec<u8> {
    let mut bytes = (text.len() as u16).to_be_bytes().to_vec();
    bytes.extend_from_slice(text.as_bytes());
    bytes
}

#[test]
fn every_store_session_round_trips_as_one_byte_before_the_build() {
    let head = head();
    let build = blob(&build().to_text());
    for (byte, session) in ALL.into_iter().enumerate() {
        let bytes = answer(session).encode().unwrap();
        assert_eq!(bytes[..head.len()], head[..], "{session:?}");
        assert_eq!(usize::from(bytes[head.len()]), byte, "{session:?}");
        assert_eq!(bytes[head.len() + 1..], build[..], "{session:?}");
        assert_eq!(Answer::decode(&bytes).unwrap(), answer(session));
    }
}

/// A daemon that is ready says so for an ordinary connection (4) and for one
/// on its reserved slot (5), with the same facts; no other phase follows.
#[test]
fn a_ready_daemon_says_when_a_connection_is_on_its_reserved_slot() {
    let trailing = |bytes: &mut Vec<u8>| {
        bytes.push(StoreSession::Open as u8);
        bytes.extend_from_slice(&blob(&build().to_text()));
    };
    let mut expected = answer(StoreSession::Open);
    if let Reply::Hello(status) = &mut expected.reply {
        status.phase = DaemonPhase::Recovery;
    }
    let mut bytes = before_trailing(5, ["3.50.4", "postgresql/17.6"]);
    trailing(&mut bytes);
    assert_eq!(expected.encode().unwrap(), bytes);
    assert_eq!(Answer::decode(&bytes).unwrap(), expected);
    for (phase, versions) in [(5, ["", ""]), (6, ["3.50.4", "postgresql/17.6"])] {
        let mut bytes = before_trailing(phase, versions);
        trailing(&mut bytes);
        assert!(Answer::decode(&bytes).is_err(), "{phase}");
    }
}

#[test]
fn an_unknown_store_session_byte_or_a_trailing_byte_is_refused() {
    for bad in [6u8, 7, 0x80, 0xff] {
        let mut bytes = head();
        bytes.push(bad);
        bytes.extend_from_slice(&blob(&build().to_text()));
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

/// An earlier build's answer: one that ends before the Store session byte
/// (before D11), or after it with no build (before one-root). Both are
/// refused, so the caller reads an unreadable answer: a daemon of another
/// build, alive, never gone.
#[test]
fn an_answer_without_its_store_session_or_build_is_refused() {
    assert!(Answer::decode(&head()).is_err());
    assert!(Answer::decode(&before_trailing(1, ["", ""])).is_err());
    let mut no_build = head();
    no_build.push(StoreSession::Open as u8);
    assert!(Answer::decode(&no_build).is_err());
}

#[test]
fn the_build_round_trips_as_its_stamp_and_sha256() {
    for build in [
        build(),
        DaemonBuild {
            stamp: format!("{COMMIT}:dirty"),
            sha256: [0xab; 32],
        },
        DaemonBuild {
            stamp: "unknown".to_owned(),
            sha256: [0; 32],
        },
    ] {
        let text = build.to_text();
        assert!(text.len() <= DaemonBuild::MAX, "{text}");
        assert_eq!(text.split_once(' ').unwrap().1, build.sha256_hex());
        assert_eq!(build.sha256_hex().len(), 64);
        assert_eq!(DaemonBuild::parse(&text).unwrap(), build);
        let mut answer = answer(StoreSession::Open);
        if let Reply::Hello(status) = &mut answer.reply {
            status.build = build.clone();
        }
        assert_eq!(Answer::decode(&answer.encode().unwrap()).unwrap(), answer);
    }
}

/// A build of another shape is refused, among them the forms the build
/// before content identity sent (a stamp alone, or a stamp and the
/// executable's device, inode, size and modification time).
#[test]
fn a_build_of_another_shape_is_refused() {
    let hex = "ab".repeat(32);
    for bad in [
        String::new(),
        format!("{COMMIT}:clean"),
        "unknown".to_owned(),
        format!("{COMMIT}:clean 16777231:42:67108864:1765000000123456789"),
        format!("abc:clean {hex}"),
        format!("{COMMIT}:maybe {hex}"),
        format!("{COMMIT}:clean {}", &hex[..62]),
        format!("{COMMIT}:clean {hex}00"),
        format!("{COMMIT}:clean {}", hex.to_uppercase()),
        format!("{COMMIT}:clean {}zz", &hex[..62]),
        format!("{COMMIT}:clean  {hex}"),
    ] {
        assert!(DaemonBuild::parse(&bad).is_err(), "{bad}");
        let mut bytes = head();
        bytes.push(StoreSession::Open as u8);
        bytes.extend_from_slice(&blob(&bad));
        assert!(Answer::decode(&bytes).is_err(), "{bad}");
    }
}
