//! The bucket probe (layerfs-project#227 §2.3): `bucket.reach` and
//! `bucket.credentials`, one signed listing request against the fault
//! peer (`layerfs-store/tests/support/doctor_s3.rs`). Rewritten from
//! `backup_target.rs`'s default (non-`--full`) cases; its write test cases
//! moved to `layerfs-store`'s `tests/bucket/write_test.rs` with the write
//! test. Nothing in the home changes, and no key reaches the verdict.
use crate::peer::{Mode, Server};
use layerfs_home::disk::{self, paths, write_entity};
use layerfs_inspect::doctor::probe::{self, Options, Probe};
use layerfs_inspect::doctor::verdict::{Reason, Status, Verdict};
use layerfs_inspect::node::kind::{Id, Kind};
use layerfs_inspect::node::Node;
use layerfs_protocol::sdk::SdkValue;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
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
            "layerfs-probe-bucket-{}-{}",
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

    fn verdict(&self) -> Verdict {
        self.within(probe::budget(Kind::Bucket))
    }

    fn within(&self, budget: Duration) -> Verdict {
        let before = contents(&self.home);
        let node = Node::new(Id::new(Kind::Bucket, "production"));
        let options = Options::default();
        let probe = Probe {
            home: &self.home,
            node: &node,
            options: &options,
            deadline: Instant::now() + budget,
        };
        let found = probe::probe(&probe);
        assert_eq!(before, contents(&self.home));
        let text = format!("{found:?}");
        assert!(
            !text.contains("mock-access-key") && !text.contains("mock-secret-key"),
            "{text}"
        );
        if matches!(found.status, Status::Error) {
            let check = probe::check_of(found.check.unwrap()).unwrap();
            assert_eq!(check.kind, Kind::Bucket);
            assert_eq!(
                found.evidence.get_text("bucket"),
                Some("production"),
                "{found:?}"
            );
            assert!(
                found.remedy.is_none() && found.no_fix_reason.is_some(),
                "{found:?}"
            );
        }
        found
    }

    fn requests(&self) -> usize {
        self.server.state.lock().unwrap().requests.len()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn contents(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut result = BTreeMap::new();
    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            result.extend(contents(&path));
        } else {
            result.insert(path.clone(), std::fs::read(path).unwrap());
        }
    }
    result
}

fn is(found: &Verdict, status: Status, check: &str) {
    assert_eq!(
        (found.status, found.check),
        (status, Some(check)),
        "{found:?}"
    );
}

#[test]
fn a_bucket_that_answers_one_read_only_page_is_ok() {
    let f = Fixture::new(Mode::default());
    assert_eq!(f.verdict(), Verdict::ok());
    let state = f.server.state.lock().unwrap();
    assert_eq!(state.requests.len(), 1);
    assert_eq!(state.requests[0].method, "GET");
}

#[test]
fn a_refused_key_is_bucket_credentials() {
    for (mode, code) in [
        (
            Mode {
                list_denied: true,
                ..Mode::default()
            },
            "AccessDenied",
        ),
        (
            Mode {
                signature_failure: true,
                ..Mode::default()
            },
            "SignatureDoesNotMatch",
        ),
    ] {
        let f = Fixture::new(mode);
        let found = f.verdict();
        is(&found, Status::Error, "bucket.credentials");
        assert_eq!(found.evidence.get_int("http_status"), Some(403));
        assert_eq!(found.evidence.get_text("s3_code"), Some(code));
        assert!(found
            .no_fix_reason
            .as_deref()
            .unwrap()
            .contains("backup connect"));
        assert_eq!(f.requests(), 1);
    }
}

#[test]
fn another_refusal_is_bucket_reach_without_echoing_its_body() {
    let f = Fixture::new(Mode {
        region_failure: true,
        ..Mode::default()
    });
    let found = f.verdict();
    is(&found, Status::Error, "bucket.reach");
    assert_eq!(found.evidence.get_int("http_status"), Some(400));
    assert_eq!(
        found.evidence.get_text("s3_code"),
        Some("AuthorizationHeaderMalformed")
    );
    assert_eq!(found.evidence.get_text("phase"), Some("http_response"));
    assert_eq!(f.requests(), 1);
}

#[test]
fn a_key_the_home_does_not_keep_is_bucket_credentials_and_sends_nothing() {
    let f = Fixture::new(Mode::default());
    layerfs_store::backup::secret::remove(&f.home, "production").unwrap();
    let found = f.verdict();
    is(&found, Status::Error, "bucket.credentials");
    assert!(found.evidence.get_text("cause").is_some(), "{found:?}");
    assert_eq!(f.requests(), 0);
    // a record from before 2.0 names no access key
    let record = SdkValue::map([
        ("name", SdkValue::text("production")),
        ("provider", SdkValue::text("minio")),
        ("endpoint", SdkValue::text(&f.server.endpoint)),
        ("bucket", SdkValue::text("bucket")),
        ("prefix", SdkValue::text("saved/prefix")),
        ("region", SdkValue::text("us-east-1")),
        ("key", SdkValue::text("file:/no/such/credentials")),
    ]);
    write_entity(&paths::bucket_record(&f.home, "production"), &record).unwrap();
    let found = f.verdict();
    is(&found, Status::Error, "bucket.credentials");
    assert_eq!(f.requests(), 0);
}

#[test]
fn a_record_that_makes_no_request_is_bucket_reach() {
    let f = Fixture::new(Mode::default());
    let record = SdkValue::map([
        ("name", SdkValue::text("production")),
        ("provider", SdkValue::text("dropbox")),
    ]);
    write_entity(&paths::bucket_record(&f.home, "production"), &record).unwrap();
    let found = f.verdict();
    is(&found, Status::Error, "bucket.reach");
    assert_eq!(
        found.evidence.get_text("cause"),
        Some("unsupported_provider")
    );
    assert_eq!(f.requests(), 0);
}

#[test]
fn an_endpoint_that_does_not_listen_is_bucket_reach() {
    let f = Fixture::new(Mode::default());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let record = SdkValue::map([
        ("name", SdkValue::text("production")),
        ("provider", SdkValue::text("minio")),
        ("endpoint", SdkValue::text(&closed)),
        ("bucket", SdkValue::text("bucket")),
        ("prefix", SdkValue::text("saved/prefix")),
        ("region", SdkValue::text("us-east-1")),
        ("access_key", SdkValue::text("mock-access-key")),
    ]);
    write_entity(&paths::bucket_record(&f.home, "production"), &record).unwrap();
    let found = f.verdict();
    is(&found, Status::Error, "bucket.reach");
    assert_eq!(
        found.evidence.get_text("cause"),
        Some("unavailable_before_send")
    );
}

#[test]
fn no_time_left_is_not_checked_and_sends_nothing() {
    let f = Fixture::new(Mode::default());
    let found = f.within(Duration::ZERO);
    assert_eq!(
        (found.status, found.reason),
        (Status::NotChecked, Some(Reason::Timeout))
    );
    assert_eq!(f.requests(), 0);
}
