//! The Hello answer's trailing `store_session` byte (layerfs-project#227
//! D11): every value round-trips, an older daemon's answer (which ends
//! before the byte) reads as `Unknown`, and an unknown byte is refused.
//! After it, the build the daemon names (one-root §3.4): it round-trips,
//! an answer without it names none, one of another shape is refused, and
//! an executable is the answered build by file identity or a clean stamp.
use layerfs_protocol::daemon::{
    Answer, DaemonBuild, DaemonPhase, DaemonStatus, FileIdentity, Reply, StoreSession,
};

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
        build: None,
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

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

#[test]
fn the_build_round_trips_after_the_store_session_byte() {
    let older = older_daemon_bytes();
    let file = FileIdentity {
        device: 16_777_231,
        inode: 42,
        size: 1 << 26,
        modified: 1_765_000_000_123_456_789,
    };
    for build in [
        DaemonBuild {
            stamp: format!("{COMMIT}:clean"),
            file: Some(file),
        },
        DaemonBuild {
            stamp: "unknown".to_owned(),
            file: None,
        },
    ] {
        let mut answer = answer(StoreSession::Open);
        if let Reply::Hello(status) = &mut answer.reply {
            status.build = Some(build.clone());
        }
        let bytes = answer.encode().unwrap();
        // the earlier answer, D11's byte, then the build: an earlier
        // decoder refuses these trailing bytes
        assert_eq!(bytes[..older.len()], older[..]);
        assert!(bytes.len() > older.len() + 1);
        assert_eq!(Answer::decode(&bytes).unwrap(), answer);
    }
    // an answer that ends after D11's byte names no build
    let bytes = answer(StoreSession::Open).encode().unwrap();
    match Answer::decode(&bytes).unwrap().reply {
        Reply::Hello(status) => assert_eq!(status.build, None),
        other => panic!("unexpected reply {other:?}"),
    }
}

#[test]
fn a_build_of_another_shape_is_refused() {
    for bad in [
        "",
        "abc:clean",
        &format!("{COMMIT}:maybe"),
        &format!("{COMMIT}:clean 1:2:3"),
        &format!("{COMMIT}:clean a:2:3:4"),
    ] {
        assert!(DaemonBuild::parse(bad).is_err(), "{bad}");
        let mut bytes = answer(StoreSession::Open).encode().unwrap();
        bytes.extend_from_slice(&(bad.len() as u16).to_be_bytes());
        bytes.extend_from_slice(bad.as_bytes());
        assert!(Answer::decode(&bytes).is_err(), "{bad}");
    }
}

#[test]
fn an_executable_is_the_answered_build_by_its_file_or_a_clean_stamp() {
    let dir = std::env::temp_dir().join(format!("lfs-build-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let write = |name: &str, stamp: &str| {
        let path = dir.join(name);
        std::fs::write(&path, format!("bin layerfs-build-identity:{stamp} more")).unwrap();
        path
    };
    let clean = format!("{COMMIT}:clean");
    let dirty = format!("{COMMIT}:dirty");
    let a = write("a", &clean);
    let started = DaemonBuild {
        stamp: clean.clone(),
        file: Some(FileIdentity::of(&a).unwrap()),
    };
    assert_eq!(
        DaemonBuild::stamp_in(&std::fs::read(&a).unwrap()),
        Some(clean.clone())
    );
    // the same file
    assert!(started.is_of(&a));
    // a copy elsewhere of the same clean commit
    let b = write("b", &clean);
    assert!(started.is_of(&b));
    // another commit
    let other = write("c", "fedcba9876543210fedcba9876543210fedcba98:clean");
    assert!(!started.is_of(&other));
    // a dirty or unknown build is only its own file
    let d = write("d", &dirty);
    let dirty_started = DaemonBuild {
        stamp: dirty.clone(),
        file: Some(FileIdentity::of(&d).unwrap()),
    };
    assert!(dirty_started.is_of(&d));
    let e = write("e", &dirty);
    assert!(!dirty_started.is_of(&e));
    let unknown = DaemonBuild {
        stamp: "unknown".to_owned(),
        file: None,
    };
    assert!(!unknown.is_of(&write("f", "unknown")));
    // the same path rewritten since it started is another build
    std::thread::sleep(std::time::Duration::from_millis(10));
    std::fs::write(&d, format!("new layerfs-build-identity:{dirty} build!")).unwrap();
    assert!(!dirty_started.is_of(&d));
    let _ = std::fs::remove_dir_all(&dir);
}
