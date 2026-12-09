//! The Sandbox side of `machine start` and `machine stop` (one root, one
//! build, 2026-12-09): the close of every Sandbox the home records on a
//! machine by its records ([`Reach::Ended`]), and the sweep a worker runs
//! when it starts serving, which closes every Sandbox of the machine's
//! previous worker. Each removes only the readable records of the
//! Sandboxes it closes and their run folders; what earlier builds left
//! (a folder with no record, an unreadable record, a retired tombstone, a
//! run-root folder no record owns) is skipped and reported, never removed.
//!
//! Nothing runs a machine or a daemon: records are written by hand, and a
//! `sleep` this test starts stands for a daemon.
#![cfg(any(target_os = "linux", target_os = "macos"))]
use layerfs_home::disk::{self, paths, write_record};
use layerfs_machine::{MachineUsers, Reach};
use layerfs_os::process::LocalProcess;
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::record::{DaemonRecord, Local};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

fn new_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lfs-close-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    disk::private_dir(&dir).unwrap();
    disk::ensure(&dir).unwrap();
    dir
}

/// A started Sandbox `name` on machine `machine`, as the home records it,
/// with `more` fields.
fn started_on(home: &Path, machine: &str, name: &str, more: &[(&str, SdkValue)]) {
    let mut fields = vec![
        ("name", t(name)),
        ("layout", SdkValue::Int(4)),
        ("machine", t(machine)),
        ("id", t(name)),
        ("platform", t("lima")),
        ("runtime", t("namespaces")),
        ("backend", t("namespaces")),
    ];
    fields.extend(more.iter().cloned());
    let record = SdkValue::Map(fields.into_iter().map(|(n, v)| (n.to_owned(), v)).collect());
    write_record(&paths::sandbox_record(home, name), &record).unwrap();
}

/// The leftovers of earlier builds a close must skip, under `home`: a
/// Sandbox folder with no record, one whose record does not parse, and
/// machine `dev`'s retired tombstones folder. Their paths.
fn junk(home: &Path) -> Vec<PathBuf> {
    let empty = paths::sandbox_dir(home, "empty");
    std::fs::create_dir_all(&empty).unwrap();
    std::fs::write(empty.join("carried"), b"{}").unwrap();
    let unread = paths::sandbox_dir(home, "unread");
    std::fs::create_dir_all(&unread).unwrap();
    std::fs::write(unread.join("record.json"), b"{ not json").unwrap();
    let retired = home.join("machine/dev/sandbox-retired");
    std::fs::create_dir_all(&retired).unwrap();
    std::fs::write(retired.join("old.json"), b"{}").unwrap();
    vec![
        empty.join("carried"),
        unread.join("record.json"),
        retired.join("old.json"),
    ]
}

/// A close by the records (a start that replaced the worker, or a stop
/// once the provider stopped it) removes the home record of each Sandbox
/// on the machine, and only those; it succeeds with the leftovers of
/// earlier builds there, skips them (a sentence of `left` for each
/// unreadable one) and leaves them as they were.
#[test]
fn a_close_by_records_removes_each_sandbox_on_the_machine_and_skips_leftovers() {
    let home = new_root("ended");
    started_on(&home, "dev", "a", &[]);
    started_on(&home, "dev", "b", &[]);
    started_on(&home, "other", "c", &[]);
    let junk = junk(&home);
    let mut sink = |_| {};
    let mut events = layerfs_home::reply::events::Events::new(&mut sink);
    let close = layerfs_sandbox::users::MACHINE.related().close_on;
    let closed = close(&home, "dev", Reach::Ended, &mut events).unwrap();
    assert_eq!(closed.closed, ["a", "b"], "{closed:?}");
    assert!(!paths::sandbox_dir(&home, "a").exists());
    assert!(!paths::sandbox_dir(&home, "b").exists());
    assert!(
        paths::sandbox_record(&home, "c").is_file(),
        "another machine's"
    );
    for path in &junk {
        assert!(path.is_file(), "{} was kept", path.display());
    }
    let left = closed.left.join(" | ");
    assert!(left.contains("Sandbox folder unread"), "{left}");
    // again: nothing more on it, the leftovers still kept
    let again = close(&home, "dev", Reach::Ended, &mut events).unwrap();
    assert!(again.closed.is_empty(), "{again:?}");
    for path in &junk {
        assert!(path.is_file(), "{} was kept", path.display());
    }
    std::fs::remove_dir_all(home).unwrap();
}

/// An unchanged `machine.start` ([`Reach::Lost`]) closes only the Sandboxes
/// the machine's worker answers it no longer holds: with no worker that
/// answers, it cannot tell, so every record stays and nothing is named,
/// not even the leftovers a start or stop reports.
#[test]
fn a_lost_sweep_with_no_answer_keeps_every_record_and_names_nothing() {
    let home = new_root("lost");
    started_on(&home, "dev", "a", &[]);
    let junk = junk(&home);
    let mut sink = |_| {};
    let mut events = layerfs_home::reply::events::Events::new(&mut sink);
    let close = layerfs_sandbox::users::MACHINE.related().close_on;
    let closed = close(&home, "dev", Reach::Lost, &mut events).unwrap();
    assert!(closed.closed.is_empty(), "{closed:?}");
    assert!(closed.left.is_empty(), "{closed:?}");
    assert!(paths::sandbox_record(&home, "a").is_file(), "a stays");
    for path in &junk {
        assert!(path.is_file(), "{} was kept", path.display());
    }
    std::fs::remove_dir_all(home).unwrap();
}

/// A worker's record of Sandbox `name` under `root`, its environment
/// process `process`, in a run folder (made here) whose `owner` marker
/// names it and is older than a start's window.
fn worker_record(root: &Path, name: &str, process: LocalProcess) -> PathBuf {
    let folder = paths::run_root(root).join(format!("layerfs-0123abcd-{name}"));
    std::fs::create_dir_all(folder.join("overlay")).unwrap();
    std::fs::write(folder.join("daemon.log"), b"x").unwrap();
    let daemon = DaemonRecord::local(Local {
        platform: "linux".to_owned(),
        name: format!("layerfs-0123abcd-{name}"),
        container: "ab".repeat(32),
        runtime: "process",
        uid: layerfs_home::lock::flock::euid(),
        gid: layerfs_home::lock::flock::egid(),
        directory: folder.display().to_string(),
        process: Some((
            process.pid,
            process.start,
            format!("{:032x}", process.boot.unwrap()),
        )),
        port: Some(9),
        image: "local".to_owned(),
        labels: Vec::new(),
        network: None,
    });
    write_record(
        &paths::sandbox_record(root, name),
        &SdkValue::map([
            ("name", t(name)),
            ("layout", SdkValue::Int(4)),
            ("environment", daemon.to_record()),
        ]),
    )
    .unwrap();
    let records = std::fs::canonicalize(root.join("sandbox")).unwrap();
    let owner = folder.join("owner");
    std::fs::write(&owner, records.join(name).as_os_str().as_encoded_bytes()).unwrap();
    (std::fs::File::open(&owner).unwrap())
        .set_modified(SystemTime::now() - Duration::from_secs(600))
        .unwrap();
    folder
}

/// A worker that starts serving closes every Sandbox of the previous
/// worker it has a readable record of: a process its record names that
/// still runs is ended (matched by pid, start time and boot), then its run
/// folder and its record folder go. What it cannot tell is a Sandbox's (a
/// folder with no record, an unreadable record) and a run-root folder no
/// record owns (an earlier build's `saved-*-home`) are kept and logged.
#[test]
fn a_starting_worker_closes_the_previous_worker_s_sandboxes_and_keeps_leftovers() {
    let root = new_root("worker");
    // one whose environment ended with the previous worker
    let mut ended = std::process::Command::new("/bin/sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let gone_process = LocalProcess::observe(ended.id()).unwrap();
    ended.kill().unwrap();
    ended.wait().unwrap();
    let gone = worker_record(&root, "gone", gone_process);
    // one whose environment still runs (an orphan of the previous worker)
    let mut orphan = std::process::Command::new("/bin/sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let orphan_process = LocalProcess::observe(orphan.id()).unwrap();
    assert!(orphan_process.alive());
    let live = worker_record(&root, "live", orphan_process);
    // leftovers of earlier builds
    let aside = paths::sandbox_dir(&root, "aside");
    std::fs::create_dir_all(&aside).unwrap();
    std::fs::write(aside.join("carried"), b"{}").unwrap();
    let unread = paths::sandbox_dir(&root, "unread");
    std::fs::create_dir_all(&unread).unwrap();
    std::fs::write(unread.join("record.json"), b"{ not json").unwrap();
    let saved = paths::run_root(&root).join("saved-1-home");
    std::fs::create_dir_all(&saved).unwrap();
    std::fs::write(saved.join("notes"), b"x").unwrap();

    let swept = layerfs_sandbox::record::sweep::worker_start(&root);
    assert!(swept.failed.is_empty(), "{swept:?}");
    assert!(!paths::sandbox_dir(&root, "gone").exists());
    assert!(!gone.exists(), "its run folder goes");
    assert!(!paths::sandbox_dir(&root, "live").exists());
    assert!(!live.exists(), "its run folder goes");
    // the orphan was ended
    let until = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = orphan.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < until, "the orphan still runs");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(!status.success(), "{status:?}");
    // the leftovers stay as they were, each kept one logged
    assert!(aside.join("carried").is_file());
    assert!(unread.join("record.json").is_file());
    assert!(saved.join("notes").is_file());
    let log = std::fs::read_to_string(root.join("log/sweep.jsonl")).unwrap_or_default();
    assert!(log.contains(r#""outcome":"kept""#), "{log}");
    // a second start finds nothing more to close
    let again = layerfs_sandbox::record::sweep::worker_start(&root);
    assert!(again.failed.is_empty(), "{again:?}");
    assert!(aside.join("carried").is_file() && saved.join("notes").is_file());
    std::fs::remove_dir_all(root).unwrap();
}
