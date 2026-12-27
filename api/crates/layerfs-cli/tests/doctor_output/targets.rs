//! The seven doctors and three trees on the command line
//! (layerfs-project#227 §6): their help, a wrong command line and a node
//! that is not there never make a home, and each doctor answers without
//! making one. The home doctor's answer reaches the walk (S1 piece C).
#[path = "../../../../../control/crates/layerfs-store/tests/support/doctor_s3.rs"]
mod peer;

use std::path::PathBuf;
use std::process::{Command, Output};
const CLI: &str = env!("CARGO_BIN_EXE_layerfs");
/// A home that is not there yet, alone in a fresh folder.
fn home(tag: &str) -> PathBuf {
    crate::common::tempdir(&format!("target-{tag}")).join("home")
}

/// Removes the folder [`home`] made.
fn remove(home: &std::path::Path) {
    std::fs::remove_dir_all(home.parent().unwrap()).unwrap();
}

fn setup_bucket(root: &std::path::Path, endpoint: &str) {
    use layerfs_home::disk::{self, paths, write_entity};
    use layerfs_protocol::sdk::SdkValue;
    disk::ensure(root).unwrap();
    layerfs_store::backup::secret::write(root, "mock", "mock-secret-key").unwrap();
    write_entity(
        &paths::bucket_record(root, "mock"),
        &SdkValue::map([
            ("name", SdkValue::text("mock")),
            ("provider", SdkValue::text("minio")),
            ("endpoint", SdkValue::text(endpoint)),
            ("bucket", SdkValue::text("bucket")),
            ("prefix", SdkValue::text("saved/prefix")),
            ("region", SdkValue::text("us-east-1")),
            ("access_key", SdkValue::text("mock-access-key")),
        ]),
    )
    .unwrap();
}

fn layerfs(root: &PathBuf, args: &[&str]) -> Output {
    Command::new(CLI)
        .args(args)
        .env("LAYERFS_ROOT", crate::root::root_of(root))
        .output()
        .unwrap()
}

#[test]
fn bucket_write_test_exits_one_and_reports_the_retained_version() {
    let root = home("retained");
    let bucket = peer::Server::new(peer::Mode {
        denied_delete: true,
        ..peer::Mode::default()
    });
    setup_bucket(&root, &bucket.endpoint);
    let out = layerfs(&root, &["backup", "test-write", "mock", "--json"]);
    remove(&root);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let report = layerfs_home::json::parse(String::from_utf8_lossy(&out.stdout).trim()).unwrap();
    assert!(!report.get_bool("ok"));
    let retained = report.get("retained").unwrap();
    assert_eq!(retained.get_text("version"), Some("owned-v1"));
    assert!(retained
        .get_text("key")
        .unwrap()
        .starts_with("saved/prefix/_layerfs_doctor/"));
}

#[test]
fn an_unversioned_bucket_reports_its_retained_key_without_a_version() {
    let root = home("unversioned");
    let bucket = peer::Server::new(peer::Mode {
        unversioned: true,
        denied_delete: true,
        ..peer::Mode::default()
    });
    setup_bucket(&root, &bucket.endpoint);
    let out = layerfs(&root, &["backup", "test-write", "mock", "--json"]);
    remove(&root);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let report = layerfs_home::json::parse(String::from_utf8_lossy(&out.stdout).trim()).unwrap();
    let retained = report.get("retained").unwrap();
    assert_eq!(
        retained.get("version"),
        Some(&layerfs_protocol::sdk::SdkValue::Null)
    );
    let token = bucket.state.lock().unwrap().token.clone();
    assert_eq!(
        retained.get_text("key").unwrap(),
        format!("saved/prefix/_layerfs_doctor/{token}")
    );
}

#[cfg(unix)]
#[test]
fn a_second_signal_before_the_answer_exits_unknown() {
    use nix::sys::signal::{kill, Signal};
    use nix::unistd::Pid;
    use std::time::{Duration, Instant};

    let root = home("double-signal");
    let bucket = peer::Server::new(peer::Mode {
        stall_get: true,
        get_stall: Some(Duration::from_millis(500)),
        ..peer::Mode::default()
    });
    setup_bucket(&root, &bucket.endpoint);
    let mut child = Command::new(CLI)
        .args(["backup", "test-write", "mock", "--json"])
        .env("LAYERFS_ROOT", crate::root::root_of(&root))
        .spawn()
        .unwrap();
    let stage = Instant::now() + Duration::from_secs(2);
    let reading = loop {
        if bucket
            .state
            .lock()
            .unwrap()
            .requests
            .iter()
            .any(|request| request.method == "GET" && request.target.contains("versionId"))
        {
            break true;
        }
        if Instant::now() >= stage {
            break false;
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    if reading {
        let pid = Pid::from_raw(child.id() as i32);
        kill(pid, Signal::SIGINT).unwrap();
        kill(pid, Signal::SIGTERM).unwrap();
    }
    let end = Instant::now() + Duration::from_secs(2);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() >= end {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    remove(&root);
    assert!(reading, "the write test never reached the stalled read");
    // the second signal before the answer ends the process at once with
    // exit 3: the outcome is unknown (the #225 stop model)
    assert_eq!(status.and_then(|status| status.code()), Some(3));
}

#[test]
fn each_doctor_s_help_is_home_free() {
    let root = home("help");
    assert!(!root.exists());
    for (args, first) in [
        (
            &["help", "home", "doctor"][..],
            "layerfs home doctor [--full] [--progress]",
        ),
        (
            &["home", "doctor", "--help"],
            "layerfs home doctor [--full] [--progress]",
        ),
        (
            &["machine", "doctor", "--help"],
            "layerfs machine doctor <machine>",
        ),
        (
            &["store", "doctor", "--help"],
            "layerfs store doctor <store>",
        ),
        (
            &["project", "doctor", "--help"],
            "layerfs project doctor <project>",
        ),
        (
            &["sandbox", "doctor", "--help"],
            "layerfs sandbox doctor <sandbox>",
        ),
        (
            &["workspace", "doctor", "--help"],
            "layerfs workspace doctor <workspace> [--progress]",
        ),
        (
            &["backup", "doctor", "--help"],
            "layerfs backup doctor <bucket>",
        ),
        (
            &["machine", "tree", "--help"],
            "layerfs machine tree <machine> [--full]",
        ),
        (
            &["sandbox", "tree", "--help"],
            "layerfs sandbox tree <sandbox> [--full]",
        ),
        (
            &["store", "tree", "--help"],
            "layerfs store tree <store> [--full]",
        ),
        (
            &["backup", "test-write", "--help"],
            "layerfs backup test-write <bucket>",
        ),
    ] {
        let out = layerfs(&root, args);
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{args:?}: {out:?}");
        assert!(text.starts_with(first), "{args:?}: {text}");
        assert!(!root.exists());
    }
    remove(&root);
}

#[test]
fn wrong_command_lines_are_usage_errors_without_effects() {
    let root = home("invalid");
    assert!(!root.exists());
    for args in [
        &["doctor", "--all"][..],
        &["doctor", "host"],
        &["home", "doctor", "--timeout", "1s"],
        &["machine", "doctor"],
        &["project", "doctor", "shop/api", "--full"],
        &["backup", "doctor", "r2", "--full"],
        &["workspace", "doctor"],
        &["machine", "tree"],
        &["sandbox", "tree", "sb", "--fail-on", "error"],
        &["backup", "test-write"],
        &["store", "doctor", "shop", "--integrity"],
        &["sandbox", "doctor", "a", "b"],
        &["backup", "doctor", "r2", "--write-test"],
        &["backup", "doctor", "r2", "--progress"],
    ] {
        let out = layerfs(&root, args);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
        assert!(!root.exists(), "{args:?} made a home");
    }
    remove(&root);
}

#[test]
fn each_doctor_answers_or_refuses_without_making_a_home() {
    let root = home("families");
    assert!(!root.exists());
    // the home: a report, exit 0
    let out = layerfs(&root, &["home", "doctor", "--detail", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let report = layerfs_home::json::parse(String::from_utf8_lossy(&out.stdout).trim()).unwrap();
    assert_eq!(report.get_text("id"), Some("home"), "{report:?}");
    assert!(report.get("status").is_some(), "{report:?}");
    let out = layerfs(&root, &["home", "doctor", "--full"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(!root.exists(), "home doctor --full made a home");
    // a thing that is not there: a refusal naming it
    for args in [
        &["machine", "doctor", "missing", "--json"][..],
        &["store", "doctor", "missing", "--json"],
        &["project", "doctor", "missing/p", "--json"],
        &["sandbox", "doctor", "missing", "--json"],
        &["workspace", "doctor", "missing:w", "--json"],
        &["backup", "doctor", "missing", "--json"],
        &["machine", "tree", "missing", "--json"],
        &["sandbox", "tree", "missing", "--json"],
        &["store", "tree", "missing", "--json"],
    ] {
        let out = layerfs(&root, args);
        assert_eq!(out.status.code(), Some(125), "{args:?}: {out:?}");
        let refusal = String::from_utf8_lossy(&out.stderr);
        assert!(
            refusal.contains(r#""error":"NotFound""#),
            "{args:?}: {refusal}"
        );
        assert!(!root.exists(), "{args:?} made a home");
    }
    remove(&root);
}
