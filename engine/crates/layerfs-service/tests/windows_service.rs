//! The executable and its process-level NFS contract, with or without a Store.
#![cfg(windows)]

#[path = "../../layerfs-nfs/tests/support/client.rs"]
#[allow(dead_code)]
mod client;
#[path = "../../layerfs-daemon/tests/windows_nfs/fixture.rs"]
mod fixture;
#[path = "windows_service/process.rs"]
mod process;
#[path = "../../layerfs-daemon/tests/windows_nfs/test_store.rs"]
mod test_store;

use client::Client;
use fixture::seed;
use layerfs_daemon::application::windows::{BUILD_MARKER, SETUP_LIMIT};
use layerfs_protocol::daemon::DaemonBuild;
use layerfs_protocol::provision::daemon_setup::DaemonSetup;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

fn postgres_setup(url: &str, schema: &str, dir: &Path) -> DaemonSetup {
    fixture::setup_store(fixture::postgres(url, schema), dir).0
}

fn check_build(exe: &Path, build: &DaemonBuild) {
    let image = std::fs::read(exe).unwrap();
    assert_eq!(build.sha256, <[u8; 32]>::from(Sha256::digest(&image)));
    assert_eq!(
        format!("layerfs-build-identity:{}", build.stamp).as_bytes(),
        BUILD_MARKER
    );
    assert!(image.windows(BUILD_MARKER.len()).any(|s| s == BUILD_MARKER));
}

#[test]
fn the_service_image_carries_the_shared_daemon_stamp() {
    let path = process::test_daemon();
    let image = std::fs::read(path).unwrap();
    let prefix = b"layerfs-build-identity:";
    let at = image
        .windows(prefix.len())
        .position(|s| s == prefix)
        .unwrap();
    assert!(image[at..].starts_with(BUILD_MARKER));
}

#[test]
fn setup_size_and_decode_failures_never_announce_readiness() {
    use layerfs_daemon::application::windows::serve;
    for (size, expected) in [
        (SETUP_LIMIT, "setup fields"),
        (SETUP_LIMIT + 1, "setup record size"),
    ] {
        let invalid = vec![0x42; size];
        let error = serve(&invalid, |_| panic!("invalid setup announced readiness")).unwrap_err();
        assert_eq!(error, expected);
    }
}

#[test]
fn a_missing_or_uninstalled_store_does_not_acquire_an_overlay() {
    use layerfs_daemon::application::windows::serve;
    use layerfs_protocol::{
        provision::manifest::{check_destination, ProviderKind, StoreManifest, StoreProfile},
        DaemonStore,
    };
    for path in [
        r"C:relative",
        r"\\server\share\x",
        r"\\?\C:\bad",
        r"C:\a\..\b",
        r"C:\a\.\b",
        r"C:\a\\b",
        r"C:\a\file:ads",
        r"C:\a.\b",
        r"C:\a\",
        r"C:\a \b",
        r"C:\a/b",
    ] {
        assert!(
            check_destination(path, fixture::BINDING, fixture::CURSOR).is_err(),
            "{path}"
        );
    }
    let temp = std::env::temp_dir().join(format!("win-refuse-{}", std::process::id()));
    let state = temp.join("state");
    fs::create_dir(&temp).unwrap();
    fs::create_dir(&state).unwrap();
    let locator = temp
        .join("missing")
        .join("store.sqlite")
        .to_str()
        .unwrap()
        .to_owned();
    let mut record = StoreManifest {
        provider: ProviderKind::Sqlite,
        locator: locator.clone(),
        profile: StoreProfile::Normal,
        binding: fixture::BINDING.to_vec(),
        cursor_key: fixture::CURSOR,
        stack: [11; 17],
        branch: [12; 17],
        root: [1; 32],
        bytes: 123,
        host_sqlite: "3.47.2".into(),
        daemon_sqlite: None,
    };
    let make = |install| {
        fixture::setup_store(
            DaemonStore::Sqlite {
                locator: locator.clone(),
                install,
            },
            &state,
        )
        .0
    };
    let check = |m, expected| {
        let bytes = make(m).encode().unwrap();
        let err = serve(&bytes, |_| panic!("unexpected startup")).unwrap_err();
        assert_eq!(err, expected);
        assert_eq!(fs::read_dir(&state).unwrap().count(), 0);
        assert_eq!(fs::read_dir(&temp).unwrap().count(), 1);
    };
    let mut pg = postgres_setup("host=127.0.0.1", "never", &state);
    pg.idle_exit = Some(layerfs_protocol::provision::daemon_setup::IdleExit {
        after_ms: 1000,
        guard: temp.join("wrong").to_str().unwrap().into(),
    });
    assert_eq!(
        serve(&pg.encode().unwrap(), |_| panic!(
            "invalid guard started a service"
        ))
        .unwrap_err(),
        "expected local SDK session guard"
    );
    let mut absent = make(Some(record.clone()));
    absent.idle_exit = Some(layerfs_protocol::provision::daemon_setup::IdleExit {
        after_ms: 1000,
        guard: temp.join("state.guard").to_str().unwrap().into(),
    });
    assert_eq!(
        serve(&absent.encode().unwrap(), |_| panic!(
            "missing guard started a service"
        ))
        .unwrap_err(),
        "unverified SDK session guard"
    );
    check(None, "expected loopback NFS and an existing Store");
    check(Some(record.clone()), "expected an installed SQLite Store");
    record.daemon_sqlite = Some(record.host_sqlite.clone());
    check(Some(record.clone()), "private local NTFS Store");
    record.locator.push('x');
    assert!(make(Some(record)).encode().is_err());
}
fn refused(args: &[&str], input: Vec<u8>, expected: &str) {
    let mut child = fixture::Process(
        Command::new(process::test_daemon())
            .args(args)
            .env_remove("LAYERFS_TEST_POSTGRES_URL")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    // An oversized record can exceed the pipe buffer. Keep the wait bounded
    // even if the child stops reading. Process kills it on a failed assertion.
    let mut pipe = child.0.stdin.take().unwrap();
    let writer = std::thread::spawn(move || pipe.write_all(&input));
    let deadline = Instant::now() + Duration::from_secs(8);
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "startup did not refuse the record"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    writer.join().unwrap().unwrap();
    assert_eq!(status.code(), Some(1));
    let mut out = String::new();
    child
        .0
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut out)
        .unwrap();
    assert!(out.is_empty());
    child
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut out)
        .unwrap();
    assert_eq!(out.trim_end(), format!("layerfs-service: {expected}"));
}

#[test]
fn private_stream_is_the_only_mode_and_errors_are_redacted() {
    const START: &str = "--windows-nfs-stdin";
    for args in [
        &[][..],
        &["--config", "private-file"],
        &[START, "private-argument"],
    ] {
        refused(
            args,
            Vec::new(),
            "expected --windows-nfs-stdin and a private setup stream",
        );
    }
    refused(&[START], vec![0x42; SETUP_LIMIT + 1], "setup record size");
    let dir = std::env::temp_dir().join(format!("win-service-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let input = dir.join("pre-existing");
    fs::write(&input, b"owned").unwrap();
    let setup = postgres_setup("host=127.0.0.1 password=never-print", "unused", &dir);
    refused(
        &[START],
        setup.encode().unwrap(),
        "expected a fresh overlay directory",
    );
    assert_eq!(fs::read(&input).unwrap(), b"owned");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
}

#[test]
fn a_partial_setup_cannot_keep_the_service_waiting_forever() {
    let mut child = fixture::Process(
        Command::new(process::test_daemon())
            .arg("--windows-nfs-stdin")
            .env_remove("LAYERFS_TEST_POSTGRES_URL")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut pipe = child.0.stdin.take().unwrap();
    pipe.write_all(b"partial setup, never print").unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "still waiting for EOF");
        std::thread::sleep(Duration::from_millis(10));
    };
    drop(pipe);
    assert_eq!(status.code(), Some(1));
    let mut out = String::new();
    child
        .0
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut out)
        .unwrap();
    assert!(out.is_empty());
    child
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut out)
        .unwrap();
    assert_eq!(out.trim_end(), "layerfs-service: setup input deadline");
}
