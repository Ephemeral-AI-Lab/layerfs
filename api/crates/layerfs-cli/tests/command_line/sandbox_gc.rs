//! `layerfs sandbox gc --trigger` (design D, #848 §7.13): the hidden word that
//! runs one sweep of the home's Sandbox records. Its contract is exactly one
//! terminating line per invocation — `scan` for the side that ran the scan,
//! one `left` for a side that did not — with `USAGE` == 2 for any other
//! spelling and 125 only when even that line cannot be written.
//!
//! The fixture is Store-backed: a real SQLite Store gives the sweep a Store to
//! read, so the one removable record is the whole path from a home record and
//! a same-generation tombstone through the fresh Store read to the folder's
//! deletion.
#![cfg(any(target_os = "linux", target_os = "macos"))]
use crate::common::{layerfs, run, tempdir, text};
use layerfs_home::disk::{self, paths, write_record};
use layerfs_home::lock::flock;
use layerfs_home::names::HOST_MACHINE;
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::record::SandboxTombstone;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const GENERATION: &str = "p1:aa11.sandbox:0000000000000010:aa";

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

/// A new home under the test tmpdir, which CI points at a real (non-tmpfs)
/// file system: a SQLite Store refuses a memory-backed one.
fn new_home(tag: &str) -> PathBuf {
    let home = tempdir(&format!("gc-trigger-{tag}"));
    disk::ensure(&home).unwrap();
    home
}

fn run_trigger(home: &Path) -> std::process::Output {
    run(&mut layerfs(home, &["sandbox", "gc", "--trigger"]))
}

/// The decoded lines of the home's `log/sweep.jsonl`, in append order.
fn logged(home: &Path) -> Vec<SdkValue> {
    let text =
        std::fs::read_to_string(paths::log_dir(home).join("sweep.jsonl")).unwrap_or_default();
    (text.lines())
        .filter_map(|line| layerfs_home::json::parse(line).ok())
        .collect()
}

fn of_kind(home: &Path, kind: &str) -> Vec<SdkValue> {
    (logged(home))
        .into_iter()
        .filter(|line| line.get_text("kind") == Some(kind))
        .collect()
}

/// The real SQLite Store the seeded record's daemon names.
fn seed_store(home: &Path) -> bool {
    matches!(
        layerfs_store::backend::sqlite::create::create(home, "shop", Some(HOST_MACHINE)),
        Ok(_)
    )
}

/// A started record of Sandbox `name` with one daemon of Store `shop`, whose
/// runtime the same-generation tombstone says was confirmed stopped.
fn seed_confirmed_stopped(home: &Path, name: &str) {
    write_record(
        &paths::sandbox_record(home, name),
        &SdkValue::map([
            ("v", SdkValue::Int(1)),
            ("layout", SdkValue::Int(4)),
            ("name", t(name)),
            ("machine", t(HOST_MACHINE)),
            ("generation", t(GENERATION)),
            (
                "daemons",
                SdkValue::List(vec![SdkValue::map([
                    ("store", t("shop")),
                    ("workspaces", SdkValue::Int(4)),
                    ("state", t("started")),
                ])]),
            ),
            ("id", t("runtime-1")),
        ]),
    )
    .unwrap();
    SandboxTombstone {
        name: name.to_owned(),
        machine: HOST_MACHINE.to_owned(),
        generation: GENERATION.to_owned(),
        retired_ms: disk::now_ms(),
    }
    .write(home)
    .unwrap();
}

#[test]
fn the_trigger_collects_a_confirmed_stopped_record() {
    let home = new_home("collect");
    if !seed_store(&home) {
        eprintln!("skipping: this file system cannot hold a SQLite Store");
        return;
    }
    seed_confirmed_stopped(&home, "s1");

    let out = run_trigger(&home);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(text(&out.stdout).is_empty(), "{}", text(&out.stdout));

    let scans = of_kind(&home, "scan");
    assert_eq!(scans.len(), 1, "{scans:?}");
    let counts = scans[0].get("counts").expect("counts");
    assert_eq!(counts.get_int("removed"), Some(1), "{counts:?}");
    assert_eq!(counts.get_int("candidates"), Some(1), "{counts:?}");
    assert_eq!(counts.get_int("left"), Some(0), "{counts:?}");
    assert_eq!(scans[0].get_text("outcome"), Some("completed"));

    assert!(
        !paths::sandbox_dir(&home, "s1").exists(),
        "the collected record's folder is still there"
    );
    assert!(
        !paths::sandbox_dir(&home, "s1").join("record.json").exists(),
        "the collected record is still there"
    );
    // The tombstone is the evidence the scan rested on, and it stays.
    assert!(SandboxTombstone::read(&home, HOST_MACHINE, "s1")
        .unwrap()
        .is_some());
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn an_empty_home_is_still_one_scan_line() {
    let home = new_home("empty");
    let out = run_trigger(&home);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let scans = of_kind(&home, "scan");
    assert_eq!(scans.len(), 1, "{scans:?}");
    let counts = scans[0].get("counts").expect("counts");
    assert_eq!(counts.get_int("records"), Some(0), "{counts:?}");
    assert_eq!(counts.get_int("removed"), Some(0), "{counts:?}");
    assert!(of_kind(&home, "left").is_empty());
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn a_held_scan_lock_leaves_one_left_and_no_scan() {
    let home = new_home("held");
    let dir = home.join("sandbox").join(".reconcile");
    disk::private_dir(&dir).unwrap();
    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("lock"))
        .unwrap();
    assert!(
        flock::try_lock(&held, true).unwrap(),
        "the test holds the lock"
    );

    let out = run_trigger(&home);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let left = of_kind(&home, "left");
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0].get_text("reason"), Some("scan-running"));
    assert!(
        of_kind(&home, "scan").is_empty(),
        "a side that did not scan wrote a scan"
    );
    flock::unlock(&held);
    drop(held);
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn unreadable_records_are_left_and_kept() {
    let home = new_home("unreadable");
    let dir = paths::sandbox_dir(&home, "s1");
    disk::private_dir(&dir).unwrap();
    std::fs::write(dir.join("record.json"), b"{not json").unwrap();

    let out = run_trigger(&home);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let scans = of_kind(&home, "scan");
    assert_eq!(scans.len(), 1, "{scans:?}");
    let counts = scans[0].get("counts").expect("counts");
    assert_eq!(counts.get_int("records"), Some(1), "{counts:?}");
    assert_eq!(counts.get_int("removed"), Some(0), "{counts:?}");
    assert_eq!(counts.get_int("left"), Some(1), "{counts:?}");
    assert!(dir.exists(), "an unreadable record was deleted");
    let left = of_kind(&home, "left");
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0].get_text("reason"), Some("record-unreadable"));
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn any_other_spelling_is_a_usage_error_without_a_scan() {
    let home = new_home("usage");
    for words in [
        &["sandbox", "gc"][..],
        &["sandbox", "gc", "--trigger", "now"][..],
        &["sandbox", "gc", "--other"][..],
    ] {
        let out = run(&mut layerfs(&home, words));
        assert_eq!(
            out.status.code(),
            Some(2),
            "{words:?}: {}",
            text(&out.stderr)
        );
        assert!(text(&out.stdout).is_empty(), "{words:?}");
    }
    assert!(
        of_kind(&home, "scan").is_empty() && of_kind(&home, "left").is_empty(),
        "a wrong spelling wrote a sweep line"
    );
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn a_log_that_cannot_be_opened_refuses_before_any_effect() {
    let home = new_home("refused");
    // `log/sweep.jsonl` as a directory: opening it for append fails for any
    // uid, before the scan looks at a record.
    let log = paths::log_dir(&home);
    disk::private_dir(&log).unwrap();
    std::fs::create_dir(log.join("sweep.jsonl")).unwrap();
    let out = run_trigger(&home);
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
    assert!(of_kind(&home, "scan").is_empty());
    assert!(of_kind(&home, "left").is_empty());
    let _ = std::fs::remove_dir_all(home);
}

/// A `sandbox create` is a trigger point even when the create itself fails
/// later: it claims the spawn window and starts the detached
/// `sandbox gc --trigger` in its own process group, which writes the one
/// `scan` line. The create never waits for it.
#[test]
fn a_sandbox_create_word_starts_a_detached_scan() {
    let home = new_home("create-spawn");
    // `box` cannot start here (no daemon bundle), but the trigger runs before
    // the start, which is the point.
    let out = run(&mut layerfs(&home, &["sandbox", "create", "box"]));
    let deadline = Instant::now() + Duration::from_secs(15);
    while of_kind(&home, "scan").is_empty() {
        assert!(
            Instant::now() < deadline,
            "no scan line after 15 s: {}",
            text(&out.stderr)
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        of_kind(&home, "scan").len(),
        1,
        "the create started more than one scan"
    );
    // The window is the claim the create made, with the child it started.
    let window =
        std::fs::read_to_string(home.join("sandbox").join(".reconcile").join("last-spawn"))
            .expect("the create's spawn window");
    assert!(window.contains("\"nonce\""), "{window}");
    assert!(window.contains("\"child\""), "{window}");
    let _ = std::fs::remove_dir_all(home);
}
