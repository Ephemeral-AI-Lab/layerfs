//! The executable and its process-level NFS contract, with or without a Store.
#![cfg(windows)]

#[path = "../../layerfs-nfs/tests/support/client.rs"]
#[allow(dead_code)]
mod client;
#[path = "../../layerfs-daemon/tests/windows_nfs/fixture.rs"]
mod fixture;
#[path = "windows_service/process.rs"]
mod process;

use client::Client;
use fixture::seed;
use layerfs_daemon::application::windows::{BUILD_MARKER, SETUP_LIMIT};
use layerfs_protocol::daemon::DaemonBuild;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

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
    let (setup, _, _) = fixture::setup("host=127.0.0.1 password=never-print", "unused", &dir);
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
