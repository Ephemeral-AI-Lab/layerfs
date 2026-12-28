//! `backup/bucket/probe.rs` and `backup/bucket/write_test.rs`
//! (layerfs-project#227 §2.3, §5): one signed listing request, and the
//! write test `backup test-write` runs, against the fault peer. Moved from
//! `layerfs-inspect`'s `tests/doctor/backup_target.rs`: nothing is written
//! without enabled versioning, a refused list does not keep the write test
//! from running, every mutation is sent once, and an object the test could
//! not delete is named by its exact key and owned version.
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
    for name in ["versioning", "put", "get", "delete"] {
        assert_eq!(step(&tested, name).as_deref(), Some("ok"), "{name}");
    }
    assert_eq!(tested.retained, None);
    let state = f.server.state.lock().unwrap();
    assert!(!state.versions.contains_key("owned-v1"));
    assert!(state.versions.contains_key("replacement-v2"));
}

#[test]
fn unversioned_and_capability_denied_destinations_receive_no_put() {
    for mode in [
        Mode {
            unversioned: true,
            ..Mode::default()
        },
        Mode {
            versioning_denied: true,
            ..Mode::default()
        },
    ] {
        let f = Fixture::new(mode);
        let tested = f.tested(Some(until()));
        assert!(!tested.ok());
        assert_ne!(step(&tested, "versioning").as_deref(), Some("ok"));
        assert_eq!(step(&tested, "put"), None);
        assert_eq!(f.methods("PUT"), 0);
        assert_eq!(f.server.state.lock().unwrap().requests.len(), 1);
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
    assert_eq!(f.server.state.lock().unwrap().requests.len(), 2);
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
    assert_eq!(step(&tested, "get").as_deref(), Some("ok"));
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
    use layerfs_store::backup::bucket::write_test::{run, STEP_WINDOW};
    use layerfs_store::backup::s3_api::S3Client;

    assert_eq!(STEP_WINDOW, Duration::from_secs(10));
    const STEP: Duration = Duration::from_secs(2);
    let name = "write_test::a_get_using_its_entire_window_still_allows_owned_cleanup";
    if !crate::shortened::shortened(name, &[("LAYERFS_TEST_BUCKET_STEP_MS", 2_000)]) {
        return;
    }
    let f = Fixture::new(Mode {
        stall_get: true,
        get_stall: Some(STEP + Duration::from_millis(200)),
        ..Mode::default()
    });
    let mut config = f.server.config();
    config.io_timeout = STEP + Duration::from_secs(2);
    let client = S3Client::new(config).unwrap();
    let report = run(&client, None).unwrap();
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
        (1, 1, 1)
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
    let shown = evidence(&RemoteError::Unavailable("TCP: refused".into()));
    assert_eq!(shown.get_text("phase"), Some("tcp"));
}
