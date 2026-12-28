//! G and J for SQLite `store upgrade` (#804 §11): the upgrade runs in a
//! separate process, through the small step of `support/small_step.rs` (this
//! release ships none), and stops at the test failpoint after statement `n`
//! (`BEGIN`, the step's last statement, `COMMIT`), reports on the crash
//! gate and is SIGKILLed there: no Drop, no ROLLBACK and no close runs. All is
//! one transaction, and a statement that ended it early would leave its commit
//! frame in the WAL for the next stop to find; `sqlite.rs` stops after every
//! statement (`a_failpoint_after_each_statement_before_commit_rolls_back`),
//! with a rollback in place of the kill. The Store is
//! then wholly old (before COMMIT) or wholly new (after it), its format
//! read says which, and a re-run converges. At the stop after COMMIT and
//! before the checkpoint the WAL holds exactly one commit frame: the
//! upgrade's one write transaction (J).
#![cfg(any(target_os = "macos", target_os = "linux"))]
use crate::support;

use layerfs_persistence::read_heads;
use layerfs_persistence::upgrade::{sqlite_format, UpgradeOutcome, UpgradeRequest};
use std::io::Read;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};
use support::small_step::{old_copy, upgrade, NEW, OLD, STATEMENTS};
use support::upgrade::SQLITE_FIXTURES;
use support::Temp;

const STORE_ENV: &str = "LAYERFS_UPGRADE_CRASH_STORE";
const FAILPOINT_ENV: &str = "LAYERFS_UPGRADE_CRASH_FAILPOINT";
const GATE_ENV: &str = "LAYERFS_UPGRADE_CRASH_GATE";

/// The statements a run is killed after: `BEGIN IMMEDIATE`, the step's last
/// one and `COMMIT`.
const KILLS: [u32; 3] = [1, STATEMENTS - 1, STATEMENTS];

/// The child body, run only by the parent's re-exec: on its own it is
/// NOT_RUN.
#[test]
fn crash_child() {
    let Some(store) = std::env::var_os(STORE_ENV) else {
        eprintln!("NOT_RUN: crash_child runs only inside the crash test's child process");
        return;
    };
    let failpoint: u32 = std::env::var(FAILPOINT_ENV).unwrap().parse().unwrap();
    let request = UpgradeRequest {
        cancel: &AtomicBool::new(false),
        failpoint: Some(failpoint),
    };
    let outcome = upgrade(Path::new(&store), &request, &mut |_| {});
    panic!("the parent did not SIGKILL the run: {outcome:?}");
}

struct KillOnDrop(Option<Child>);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// `(frames, commit frames)` of the WAL beside `store` whose salts match
/// its header (the frames SQLite's recovery would consider).
fn wal_frames(store: &Path) -> (usize, usize) {
    let Ok(bytes) = std::fs::read(with_suffix(store, "-wal")) else {
        return (0, 0);
    };
    if bytes.len() < 32 {
        return (0, 0);
    }
    let page = u32::from_be_bytes(bytes[8..12].try_into().unwrap()) as usize;
    let salts = &bytes[16..24];
    let (mut frames, mut commits, mut at) = (0, 0, 32);
    while at + 24 + page <= bytes.len() && &bytes[at + 8..at + 16] == salts {
        frames += 1;
        if bytes[at + 4..at + 8] != [0; 4] {
            commits += 1;
        }
        at += 24 + page;
    }
    (frames, commits)
}

fn user_version(path: &Path) -> i64 {
    let c = rusqlite::Connection::open(path).unwrap();
    let v = c
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    let check: String = c
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(check, "ok");
    c.close().unwrap();
    v
}

/// Runs the child to failpoint `n`, kills it there and returns what the
/// WAL held at the kill.
fn kill_at(store: &Path, n: u32) -> (usize, usize) {
    let gate = PathBuf::from(format!(
        "/tmp/lfs-upgrade-gate-{}-{n}.sock",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&gate);
    let listener = std::os::unix::net::UnixListener::bind(&gate).unwrap();
    listener.set_nonblocking(true).unwrap();
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "sqlite_crash::crash_child", "--nocapture"])
        .env(STORE_ENV, store)
        .env(FAILPOINT_ENV, n.to_string())
        .env(GATE_ENV, &gate)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut child = KillOnDrop(Some(child));
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if let Some(status) = child.0.as_mut().unwrap().try_wait().unwrap() {
                    panic!("failpoint {n}: the child ended before the gate: {status}");
                }
                assert!(Instant::now() < deadline, "failpoint {n}: never reached");
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(e) => panic!("gate: {e}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let mut ready = [0u8; 2];
    stream.read_exact(&mut ready).unwrap();
    assert_eq!(&ready, b"R\n", "failpoint {n}: one readiness line");
    let wal = wal_frames(store);
    let mut running = child.0.take().unwrap();
    running.kill().unwrap();
    let status = running.wait().unwrap();
    assert_eq!(status.signal(), Some(9), "failpoint {n}: SIGKILLed");
    drop(stream);
    let _ = std::fs::remove_file(&gate);
    wal
}

#[test]
fn killed_within_the_upgrade_the_store_is_wholly_old_or_new_and_a_rerun_converges() {
    for folder in SQLITE_FIXTURES {
        crash_sweep(folder);
    }
}

fn crash_sweep(folder: &str) {
    let temp = Temp::new("upgrade-crash-heads");
    let heads = read_heads(&old_copy(temp.path(), folder)).unwrap();
    for n in KILLS {
        let temp = Temp::new("upgrade-crash");
        let store = old_copy(temp.path(), folder);
        let (frames, commits) = kill_at(&store, n);
        let committed = n == STATEMENTS;
        // J: the upgrade's one write transaction is one WAL commit frame.
        assert_eq!(
            commits,
            usize::from(committed),
            "{folder} failpoint {n}: {frames} frames"
        );
        let (version, raw) = if committed { (5, NEW) } else { (4, OLD) };
        let format = sqlite_format(&store).unwrap();
        assert_eq!(format.version, Some(version), "failpoint {n}");
        assert_eq!(user_version(&store), raw, "failpoint {n}");
        let request = UpgradeRequest {
            cancel: &AtomicBool::new(false),
            failpoint: None,
        };
        let report = upgrade(&store, &request, &mut |_| {}).unwrap();
        let expected = if committed {
            UpgradeOutcome::Current
        } else {
            UpgradeOutcome::Upgraded
        };
        assert_eq!(report.outcome, expected, "failpoint {n}");
        assert!(
            report.warnings.is_empty(),
            "failpoint {n}: {:?}",
            report.warnings
        );
        assert_eq!(user_version(&store), NEW);
        assert_eq!(read_heads(&store).unwrap(), heads, "failpoint {n}");
    }
}
