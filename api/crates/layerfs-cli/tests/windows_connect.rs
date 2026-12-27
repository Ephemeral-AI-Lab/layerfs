//! Invalid input is refused before a PostgreSQL server or a driver is needed.
#![cfg(windows)]
#![forbid(unsafe_code)]
use std::{
    fs,
    io::Write,
    process::{Command, Stdio},
    time::{Duration, Instant, SystemTime},
};

fn rejected(url: &str, input: &[u8], expected: i32) -> String {
    let nonce = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("layerfs-login-{}-{nonce}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_layerfs"))
        .env("LAYERFS_ROOT", &root)
        .env("LAYERFS_CALLER", "windows-connect-test")
        .args([
            "store",
            "connect",
            "lab",
            url,
            "--user",
            "user @:%+",
            "--password-stdin",
            "--synchronous-commit",
            "invalid",
            "--dry-run",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let deadline = Instant::now() + Duration::from_secs(6);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            child.kill().unwrap();
            let _ = child.wait();
            panic!("connect did not refuse before dial")
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let answer = child.wait_with_output().unwrap();
    let why = String::from_utf8(answer.stderr).unwrap();
    assert_eq!(answer.status.code(), Some(expected), "{why}");
    assert!(answer.stdout.is_empty());
    assert!(!why.contains("test-secret") && !why.contains("postgresql://me:"));
    let home = root.join("LayerFS-native");
    if home.exists() {
        fs::remove_dir(home).unwrap();
    }
    fs::remove_dir(root).unwrap();
    why
}

#[test]
fn refuse_address_options_logins_and_second_servers() {
    for url in [
        "postgresql://me:test-secret@localhost/db",
        "postgresql://h,h2/db",
        "postgresql://host/db?user=me",
        "postgresql://host/db?%70assword=test-secret",
        "postgresql://host/db?hostaddr=127.0.0.1",
        "postgresql://host/db?sslmode=disable",
        "postgresql://localhost/db?sslmode=require&user=me",
        "postgresql://localhost:0/db",
        "postgresql:///db",
        "postgresql://127.0.0.1/",
        "postgresql://host%2Chost/db",
        "postgresql://host/db#frag",
        "user=me dbname=db",
    ] {
        let why = rejected(url, b"test-secret", 125);
        assert!(why.contains("expected one postgresql"), "{why}");
    }
}

#[test]
fn one_utf8_line_and_exact_login_round_trip_before_setting_check() {
    // A deliberately invalid setting stops every allowed address before
    // dial, after the driver's role, password and endpoint round trip.
    let url = "postgresql://[::1]:5555/db?sslmode=disable";
    for line in [" p ", " p \r\n", " p \n", "test-secret#?@'=/+%: \u{4e2d}"] {
        let why = rejected(url, line.as_bytes(), 125);
        assert!(why.contains("expected synchronous_commit"), "{why}");
    }
    for line in [
        b"".as_slice(),
        b"\n",
        b"\x00",
        b"a\nb",
        b"\xff",
        &vec![b'x'; 4097],
    ] {
        let why = rejected(url, line, 2);
        assert!(why.contains("password"), "{why}");
    }
    assert!(
        rejected("postgresql://db.example/test", b"test-secret", 125)
            .contains("expected synchronous_commit")
    );
}
