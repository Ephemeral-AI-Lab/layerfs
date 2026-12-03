#![cfg(all(feature = "machine", any(target_os = "macos", target_os = "linux")))]
//! The host machine's doctor (layerfs-project#227 §3.2) beside its worker:
//! it starts no worker and leaves the control socket and lifetime lock as
//! they are, whether the worker is absent, ready, stale or owned; and a
//! Store's doctor names only an exact live worker lease as the worker's
//! (`store.mount_holders`). The host machine has no worker node (§1.1): the
//! worker's own state is `machine get --with live`'s. Reaches the walk (S1
//! piece C): built `--no-run` until integration.

use crate::fixture;

use fixture::Fixture;
use layerfs_api::{home::paths, json};
use layerfs_protocol::sdk::SdkValue;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::time::Duration;

const CLI: &str = env!("CARGO_BIN_EXE_layerfs");

fn cli(home: &Fixture, words: &[&str]) -> SdkValue {
    let output = Command::new(CLI)
        .args(words)
        .arg("--detail")
        .env("LAYERFS_ROOT", crate::root::root_of(&home.paths.home))
        .output()
        .unwrap();
    assert!(output.status.success(), "{words:?}: {output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    json::parse(text.trim()).unwrap_or_else(|error| panic!("{words:?}: {error:?}: {text}"))
}

fn machine(home: &Fixture) -> SdkValue {
    cli(
        home,
        &[
            "machine",
            "get",
            layerfs_api::names::HOST_MACHINE,
            "--with",
            "live",
        ],
    )
}

/// The host machine's doctor: its long form, rooted at the machine, with no
/// worker under it.
fn doctor(home: &Fixture) -> SdkValue {
    let host = layerfs_api::names::HOST_MACHINE;
    let report = cli(home, &["machine", "doctor", host]);
    assert_eq!(report.get_text("machine"), Some(host), "{report:?}");
    assert_eq!(
        report.get_text("id"),
        Some(format!("machine:{host}").as_str()),
        "{report:?}"
    );
    assert!(report.get("status").is_some(), "{report:?}");
    assert!(
        !matches!(report.get("workers"), Some(SdkValue::List(workers)) if !workers.is_empty()),
        "{report:?}"
    );
    report
}

fn list<'a>(value: &'a SdkValue, key: &str) -> &'a [SdkValue] {
    match value.get(key) {
        Some(SdkValue::List(rows)) => rows,
        _ => panic!("{key} is absent: {value:?}"),
    }
}

fn health(home: &Fixture) -> String {
    let live = machine(home);
    let worker = live.get("live").unwrap().get("worker").unwrap();
    worker.get_text("health").unwrap().to_owned()
}

#[test]
fn the_doctor_observes_absent_ready_stale_and_owned_without_starting() {
    let home = Fixture::new();
    let before = machine(&home);
    let live = before.get("live").unwrap();
    assert_eq!(live.get_text("machine_state"), Some("enabled"));
    assert_eq!(health(&home), "absent");
    doctor(&home);
    assert!(!home.paths.control.exists());
    assert!(!paths::host_worker_lock(&home.paths.home).exists());
    assert_eq!(health(&home), "absent", "the doctor started a worker");

    let mut worker = home.start();
    let ping = home.ping();
    let after = machine(&home);
    let fact = after.get("live").unwrap().get("worker").unwrap();
    assert_eq!(fact.get_text("health"), Some("ready"));
    for key in ["pid", "pid_start", "pid_boot", "build", "generation"] {
        assert!(ping.get(key).is_some(), "{key}: {ping:?}");
        assert_eq!(fact.get(key), ping.get(key), "{fact:?}");
    }
    assert_eq!(fact.get_int("admitted"), Some(1), "{fact:?}");
    assert_eq!(fact.get_int("queued"), Some(0));
    assert_eq!(fact.get_int("stores"), Some(0));
    assert_eq!(fact.get("last_close"), Some(&SdkValue::Null));
    doctor(&home);

    worker.kill();
    assert!(
        home.paths.control.exists(),
        "the killed worker left its socket"
    );
    assert_eq!(health(&home), "stale");
    doctor(&home);
    assert!(home.paths.control.exists(), "the doctor changed the socket");

    // A worker killed between bind and chmod leaves a socket without its
    // private mode; the next start replaces it, so it is stale.
    fs::set_permissions(&home.paths.control, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(health(&home), "stale");
    doctor(&home);
    assert!(home.paths.control.exists(), "the doctor changed the socket");

    // The same socket while a worker holds the lifetime lock (here this
    // test, as a worker between bind and chmod would): nothing replaces it,
    // so it is `owned`, not `stale`, and the doctor waits on no lock.
    let guard = home.paths.try_hold().unwrap().unwrap();
    assert_eq!(health(&home), "owned");
    doctor(&home);
    drop(guard);
    assert!(home.paths.control.exists(), "the doctor changed the socket");
}

#[test]
fn store_doctor_names_only_an_exact_live_worker_lease() {
    let home = Fixture::new();
    cli(&home, &["store", "create", "sample"]);
    let mut worker = home.start();
    let ping = home.ping();
    let dir = paths::lease_dir(&home.paths.home, "sample");
    fs::create_dir_all(&dir).unwrap();
    let worker_file = dir.join(worker.pid().to_string());
    let other_pid = std::process::id();
    fs::write(dir.join(other_pid.to_string()), "1\n").unwrap();
    fs::write(&worker_file, "1\n").unwrap();
    // the Store's own node names its mount holders (`store.mount_holders`)
    let find_holders = || {
        let report = cli(&home, &["store", "doctor", "sample"]);
        assert_eq!(report.get_text("id"), Some("store:sample"), "{report:?}");
        let evidence = report
            .get("evidence")
            .unwrap_or_else(|| panic!("{report:?}"));
        list(evidence, "holders").to_vec()
    };
    let partial = find_holders();
    assert_eq!(partial.len(), 2);
    assert!(partial
        .iter()
        .all(|row| row.get_text("kind") == Some("process")));

    let exact = format!(
        "1 {} {}\n",
        ping.get_text("pid_start").unwrap(),
        ping.get_text("pid_boot").unwrap()
    );
    fs::write(&worker_file, &exact).unwrap();
    let holders = find_holders();
    assert_eq!(holders.len(), 2);
    assert_eq!(holders[0].get_int("pid"), Some(worker.pid()));
    assert_eq!(holders[0].get_text("kind"), Some("host_worker"));
    assert_eq!(holders[1].get_int("pid"), Some(i64::from(other_pid)));
    assert_eq!(holders[1].get_text("kind"), Some("process"));
    assert_eq!(fs::read_to_string(worker_file).unwrap(), exact);
    home.drain();
    assert!(worker.wait(Duration::from_secs(5)).success());
}
