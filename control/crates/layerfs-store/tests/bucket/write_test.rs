//! One signed list and conditional diagnostic writes against a fault peer.
//! Exercise both versioned and unversioned ownership and cleanup failures.
use crate::peer::{Mode, Server};
use layerfs_home::disk::{self, paths, write_entity};
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::backup::bucket::probe::{credentials_refused, evidence, probe, Reach, Unsent};
use layerfs_store::backup::bucket::write_test::{window, write_test, WriteTest};
use layerfs_store::backup::bucket::RemoteError;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    home: PathBuf,
    server: Server,
}

impl Fixture {
    fn new(mode: Mode) -> Self {
        let home = std::env::temp_dir().join(format!(
            "layerfs-bucket-write-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        disk::ensure(&home).unwrap();
        layerfs_store::backup::secret::write(&home, "production", "mock-secret-key").unwrap();
        let server = Server::new(mode);
        let record = SdkValue::map([
            ("name", SdkValue::text("production")),
            ("provider", SdkValue::text("minio")),
            ("endpoint", SdkValue::text(&server.endpoint)),
            ("bucket", SdkValue::text("bucket")),
            ("prefix", SdkValue::text("saved/prefix")),
            ("region", SdkValue::text("us-east-1")),
            ("access_key", SdkValue::text("mock-access-key")),
        ]);
        write_entity(&paths::bucket_record(&home, "production"), &record).unwrap();
        Self { home, server }
    }

    fn tested(&self, until: Option<Instant>) -> WriteTest {
        let tested = write_test(&self.home, "production", until).unwrap();
        let text = format!("{:?}", tested.to_sdk());
        assert!(!text.contains("mock-access-key") && !text.contains("mock-secret-key"));
        tested
    }

    fn methods(&self, method: &str) -> usize {
        let state = self.server.state.lock().unwrap();
        (state.requests.iter())
            .filter(|request| request.method == method)
            .count()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn until() -> Instant {
    Instant::now() + Duration::from_secs(10)
}

/// The outcome word of step `step`; None when it did not run.
fn step(tested: &WriteTest, step: &str) -> Option<String> {
    let SdkValue::List(steps) = tested.to_sdk().get("steps").cloned().unwrap() else {
        panic!()
    };
    (steps.iter())
        .find(|found| found.get_text("step") == Some(step))
        .and_then(|found| found.get_text("outcome").map(str::to_owned))
}

#[test]
fn the_probe_sends_one_read_only_page() {
    let f = Fixture::new(Mode::default());
    assert!(matches!(
        probe(&f.home, "production", until()),
        Reach::Answered
    ));
    let state = f.server.state.lock().unwrap();
    assert_eq!(state.requests.len(), 1);
    assert!(state.requests[0].target.contains("max-keys=1"));
}

#[test]
fn the_probe_tells_a_refused_key_from_another_refusal() {
    let f = Fixture::new(Mode {
        signature_failure: true,
        ..Mode::default()
    });
    let Reach::Failed(error) = probe(&f.home, "production", until()) else {
        panic!()
    };
    assert!(credentials_refused(&error));
    let shown = evidence(&error);
    assert_eq!(shown.get_text("s3_code"), Some("SignatureDoesNotMatch"));
    assert!(!format!("{shown:?}").contains("mock-secret-key"));
    let f = Fixture::new(Mode {
        region_failure: true,
        ..Mode::default()
    });
    let Reach::Failed(error) = probe(&f.home, "production", until()) else {
        panic!()
    };
    assert!(!credentials_refused(&error));
    assert_eq!(evidence(&error).get_int("http_status"), Some(400));
}

#[test]
fn a_key_the_home_does_not_keep_sends_nothing_and_names_the_connect_again_fix() {
    let f = Fixture::new(Mode::default());
    layerfs_store::backup::secret::remove(&f.home, "production").unwrap();
    let Reach::Unsent(unsent @ Unsent::Key(_)) = probe(&f.home, "production", until()) else {
        panic!()
    };
    assert!(!unsent.message().is_empty());
    let refused = write_test(&f.home, "production", Some(until())).unwrap_err();
    let fix = refused
        .detail
        .get_text("fix")
        .unwrap_or_default()
        .to_owned();
    let expected = format!(
        "layerfs backup connect production {}/bucket/saved/prefix --access-key <key> --key-stdin",
        f.server.endpoint
    );
    assert_eq!(fix, expected);
    assert!(f.server.state.lock().unwrap().requests.is_empty());
}

#[test]
fn a_write_test_writes_reads_and_deletes_only_its_own_version() {
    let f = Fixture::new(Mode {
        replace_before_delete: true,
        ..Mode::default()
    });
    let tested = f.tested(Some(until()));
    assert!(tested.ok(), "{:?}", tested.to_sdk());
    for name in ["put", "get", "delete"] {
        assert_eq!(step(&tested, name).as_deref(), Some("ok"), "{name}");
    }
    assert_eq!(tested.retained, None);
    let state = f.server.state.lock().unwrap();
    assert!(!state.versions.contains_key("owned-v1"));
    assert!(state.versions.contains_key("replacement-v2"));
}

#[test]
fn unversioned_probe_uses_one_conditional_token_key() {
    let f = Fixture::new(Mode {
        unversioned: true,
        ..Mode::default()
    });
    let tested = f.tested(Some(until()));
    assert!(tested.ok(), "{tested:?}");
    let state = f.server.state.lock().unwrap();
    let methods: Vec<_> = state.requests.iter().map(|r| r.method.as_str()).collect();
    assert_eq!(methods, ["PUT", "GET", "DELETE"]);
    assert_eq!(state.token.len(), 64);
    let key = format!("/bucket/saved/prefix/_layerfs_doctor/{}", state.token);
    assert!(state.requests.iter().all(|r| r.target == key));
    assert!(state.versions.is_empty());
}

#[test]
fn collision_and_mismatched_token_bytes_never_authorize_blind_cleanup() {
    for mode in [
        Mode {
            collision: true,
            ..Mode::default()
        },
        Mode {
            unversioned: true,
            bad_download: true,
            ..Mode::default()
        },
    ] {
        let f = Fixture::new(mode);
        let tested = f.tested(Some(until()));
        assert_eq!((f.methods("PUT"), f.methods("DELETE")), (1, 0));
        if mode.collision {
            assert_eq!(step(&tested, "put").as_deref(), Some("refused"));
            assert!(tested.retained.is_none());
        } else {
            assert_eq!(step(&tested, "get").as_deref(), Some("integrity"));
            assert!(tested.retained.unwrap().version.is_none());
        }
    }
}

#[test]
fn lost_delete_reports_retained_and_never_replays() {
    for mode in [
        Mode {
            lost_delete: true,
            ..Mode::default()
        },
        Mode {
            error_after_delete: true,
            ..Mode::default()
        },
    ] {
        let f = Fixture::new(mode);
        let tested = f.tested(Some(until()));
        assert_eq!(step(&tested, "delete").as_deref(), Some("uncertain"));
        assert_eq!(
            tested.retained.unwrap().version.as_deref(),
            Some("owned-v1")
        );
        assert_eq!(f.methods("DELETE"), 1);
    }
}

#[test]
fn a_denied_list_does_not_keep_the_write_test_from_running() {
    let f = Fixture::new(Mode {
        list_denied: true,
        ..Mode::default()
    });
    let tested = f.tested(Some(until()));
    assert!(tested.ok(), "{:?}", tested.to_sdk());
    assert!(f.server.state.lock().unwrap().versions.is_empty());
}

#[test]
fn a_denied_put_deletes_nothing() {
    let f = Fixture::new(Mode {
        put_denied: true,
        ..Mode::default()
    });
    let tested = f.tested(Some(until()));
    assert_eq!(step(&tested, "put").as_deref(), Some("refused"));
    assert_eq!(step(&tested, "delete"), None);
    assert_eq!(tested.retained, None);
    assert_eq!(f.server.state.lock().unwrap().requests.len(), 1);
}

#[test]
fn a_lost_put_is_reconciled_never_resent_and_a_denied_delete_names_what_is_left() {
    let f = Fixture::new(Mode {
        lost_put: true,
        denied_delete: true,
        ..Mode::default()
    });
    let tested = f.tested(Some(until()));
    assert_eq!(step(&tested, "put").as_deref(), Some("uncertain"));
    assert_eq!(step(&tested, "reconcile").as_deref(), Some("ok"));
    assert_eq!(f.methods("GET"), 1);
    assert_eq!(step(&tested, "delete").as_deref(), Some("refused"));
    let left = tested.retained.clone().unwrap();
    assert!(
        left.key.starts_with("saved/prefix/_layerfs_doctor/"),
        "{left:?}"
    );
    assert_eq!(left.version.as_deref(), Some("owned-v1"));
    assert_eq!((f.methods("PUT"), f.methods("DELETE")), (1, 1));
    assert!(f
        .server
        .state
        .lock()
        .unwrap()
        .versions
        .contains_key("owned-v1"));
}

#[test]
fn a_server_error_after_put_reconciles_without_a_second_write() {
    let f = Fixture::new(Mode {
        error_after_put: true,
        ..Mode::default()
    });
    let tested = f.tested(Some(until()));
    assert_eq!(step(&tested, "put").as_deref(), Some("uncertain"));
    assert_eq!(step(&tested, "reconcile").as_deref(), Some("ok"));
    assert_eq!(step(&tested, "delete").as_deref(), Some("ok"));
    assert_eq!(
        (f.methods("PUT"), f.methods("GET"), f.methods("DELETE")),
        (1, 1, 1)
    );
    assert!(tested.retained.is_none());
    assert!(!tested.ok());
}

#[test]
fn a_corrupt_read_does_not_hide_a_failed_cleanup() {
    let f = Fixture::new(Mode {
        bad_download: true,
        denied_delete: true,
        ..Mode::default()
    });
    let tested = f.tested(Some(until()));
    assert_eq!(step(&tested, "get").as_deref(), Some("integrity"));
    assert_eq!(step(&tested, "delete").as_deref(), Some("refused"));
    assert!(tested.retained.is_some());
}

#[test]
fn a_get_using_its_entire_window_still_allows_owned_cleanup() {
    use layerfs_store::backup::bucket::write_test::STEP_WINDOW;

    let f = Fixture::new(Mode {
        stall_get: true,
        get_stall: Some(STEP_WINDOW + Duration::from_millis(200)),
        ..Mode::default()
    });
    let report = f.tested(None);
    assert_ne!(step(&report, "get").as_deref(), Some("ok"));
    assert_eq!(step(&report, "delete").as_deref(), Some("ok"));
    assert_eq!(report.retained, None);
    assert_eq!((f.methods("PUT"), f.methods("DELETE")), (1, 1));
}

#[test]
fn cancellation_after_create_skips_get_and_reports_retained_if_delete_fails() {
    use layerfs_store::backup::bucket::write_test::write_test_cancellable;

    let f = Fixture::new(Mode {
        denied_delete: true,
        ..Mode::default()
    });
    let report = write_test_cancellable(&f.home, "production", Some(until()), &|| {
        f.methods("PUT") == 1
    })
    .unwrap();
    assert_eq!(step(&report, "put").as_deref(), Some("ok"));
    assert_eq!(step(&report, "get").as_deref(), Some("cancelled"));
    assert_eq!(step(&report, "delete").as_deref(), Some("refused"));
    assert_eq!(
        report.retained.unwrap().version.as_deref(),
        Some("owned-v1")
    );
    assert_eq!(
        (f.methods("GET"), f.methods("PUT"), f.methods("DELETE")),
        (0, 1, 1)
    );
}

#[test]
fn each_step_gets_a_fresh_window_capped_by_the_whole_test() {
    let first = window(None, Duration::from_secs(10));
    std::thread::sleep(Duration::from_millis(5));
    assert!(window(None, Duration::from_secs(10)) > first);
    let start = Instant::now();
    let capped = window(
        Some(start + Duration::from_millis(500)),
        Duration::from_secs(30),
    );
    assert!(capped <= start + Duration::from_secs(1));
}

#[test]
fn a_deadline_after_the_put_keeps_the_owned_version_and_sends_no_late_delete() {
    let f = Fixture::new(Mode {
        stall_get: true,
        ..Mode::default()
    });
    let started = Instant::now();
    let tested = f.tested(Some(started + Duration::from_millis(250)));
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(step(&tested, "put").as_deref(), Some("ok"));
    assert_ne!(step(&tested, "get").as_deref(), Some("ok"));
    assert_ne!(step(&tested, "delete").as_deref(), Some("ok"));
    let left = tested.retained.clone().unwrap();
    assert_eq!(left.version.as_deref(), Some("owned-v1"));
    assert_eq!((f.methods("PUT"), f.methods("DELETE")), (1, 0));
    assert!(f
        .server
        .state
        .lock()
        .unwrap()
        .versions
        .contains_key("owned-v1"));
}

#[test]
fn a_failed_step_s_evidence_is_words_and_numbers() {
    let shown = evidence(&RemoteError::Refused {
        status: 403,
        code: "mock-secret-key".into(),
    });
    assert_eq!(shown.get("s3_code"), Some(&SdkValue::Null));
    assert_eq!(shown.get_int("http_status"), Some(403));
    let shown = evidence(&RemoteError::Uncertain("timeout".into()));
    assert_eq!(shown.get_text("phase"), Some("exchange_after_send"));
}
