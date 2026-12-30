//! The worker op `store.diagnose` (layerfs-project#227 §4, §7.1), served
//! by a real worker: its one cut, `schema`, the Store probe's shallow cut
//! made where the file is (reached, id and format, heads, mount holders,
//! and the retained done audit `store get --with live` reads);
//! with `project`, that project's manifest as the machine's Sandboxes read
//! it (Ephemeral-AI-Lab/layerfs#749). A request without the cut and the
//! `project` cut of the removed `project doctor --full` are refused.
//!
//! The worker's table serves `layerfs_inspect::diagnose_store_in_worker`;
//! these cases pass once S1's integration points it at
//! `layerfs_inspect::doctor::probe::store::worker::in_worker`.
use layerfs_history::HistoryCatalogConfig;
use layerfs_home::disk::{self, paths, read_record, with_field, write_entity};
use layerfs_machine::route::{diagnostic_connect, Endpoint};
use layerfs_persistence::{PersistenceConfig, SqliteHandles, SqlitePersistenceProfile};
use layerfs_protocol::sdk::SdkValue;
use layerfs_storage::StoragePolicy;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const BINDING: &[u8] = b"doctor-store";

struct Fixture {
    root: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("layerfs-store-doctor-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        disk::private_dir(&root).unwrap();
        disk::ensure(&root).unwrap();
        Self { root }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// A real sqlite Store file of the fixture's identity at `path`.
fn store_file(path: &Path) -> SqliteHandles {
    disk::private_dir(path.parent().unwrap()).unwrap();
    SqliteHandles::create(
        PersistenceConfig::sqlite(path).with_sqlite_profile(SqlitePersistenceProfile::Normal),
        StoragePolicy::frozen_default(),
        &HistoryCatalogConfig {
            binding_key: BINDING.to_vec(),
            cursor_key: [9; 32],
            incarnation: 1,
        },
    )
    .unwrap()
}

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
#[ignore = "the worker of another test, which starts and ends it"]
fn worker_child() {
    if let Ok(root) = std::env::var("LAYERFS_DOCTOR_WORKER_FIXTURE_ROOT") {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        std::fs::write(
            PathBuf::from(&root).join("endpoint"),
            listener.local_addr().unwrap().to_string(),
        )
        .unwrap();
        layerfs_api::worker::serve::serve(
            listener,
            "fixture-secret".to_owned(),
            PathBuf::from(root),
        )
        .unwrap();
    }
}

/// A worker serving `root`, and its endpoint.
fn worker(root: &Path) -> (Server, Endpoint) {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "store_doctor::worker_child"])
        .env("LAYERFS_DOCTOR_WORKER_FIXTURE_ROOT", root)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let until = Instant::now() + Duration::from_secs(3);
    let endpoint = loop {
        if let Ok(text) = std::fs::read_to_string(root.join("endpoint")) {
            if let Ok(address) = text.parse() {
                break Endpoint {
                    address,
                    secret: "fixture-secret".to_owned(),
                };
            }
        }
        assert!(Instant::now() < until, "the worker did not start");
        assert!(child.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(5));
    };
    (Server(child), endpoint)
}

fn ask(endpoint: &Endpoint, args: SdkValue) -> layerfs_home::reply::outcome::Outcome {
    diagnostic_connect(endpoint, Instant::now() + Duration::from_secs(2))
        .unwrap()
        .diagnose_store(
            args,
            Some(Instant::now() + Duration::from_secs(5)),
            &mut |_| Ok(()),
        )
}

fn args(store: &str, binding: &[u8]) -> SdkValue {
    SdkValue::map([
        ("store", SdkValue::text(store)),
        ("binding", SdkValue::Bytes(binding.to_vec())),
        ("cursor", SdkValue::Bytes(vec![9; 32])),
        ("cut", SdkValue::text("schema")),
        ("heads", SdkValue::Bool(true)),
    ])
}

#[test]
fn a_worker_makes_the_schema_cut_and_refuses_retired_cuts() {
    let f = Fixture::new();
    let writer = store_file(&paths::store_file(&f.root, "one"));
    let (_server, endpoint) = worker(&f.root);
    let found = ask(&endpoint, args("one", BINDING)).unwrap();
    assert_eq!(found.get("found"), Some(&SdkValue::Bool(true)), "{found:?}");
    assert!(found.get("schema_error").is_none(), "{found:?}");
    assert!(found.get("format").is_some(), "{found:?}");
    assert_eq!(found.get_text("heads").map(str::len), Some(64), "{found:?}");
    // the Store's live mount admissions: none yet
    assert_eq!(
        found.get("mount_holders"),
        Some(&SdkValue::List(Vec::new())),
        "{found:?}"
    );
    // one page of the retained done audit, which `store get --with live`
    // reads through this cut; the compaction record left the doctor
    assert!(
        found
            .get("gc_audit")
            .and_then(|page| page.get("items"))
            .is_some(),
        "{found:?}"
    );
    assert!(found.get("compaction").is_none(), "{found:?}");
    // another Store's id: the cut names the identity, not the schema
    let other = ask(&endpoint, args("one", b"another-store")).unwrap();
    assert!(other.get_text("identity_error").is_some(), "{other:?}");
    assert!(other.get("schema_error").is_none(), "{other:?}");
    // no file
    let none = ask(&endpoint, args("two", BINDING)).unwrap();
    assert_eq!(none.get("found"), Some(&SdkValue::Bool(false)));
    // no cut (the old whole-Store scan), and the removed project cut
    for cut in [SdkValue::Null, SdkValue::text("project")] {
        let refused = ask(&endpoint, with_field(args("one", BINDING), "cut", cut)).unwrap_err();
        assert_eq!(refused.code, "InvalidInput", "{refused:?}");
    }
    drop(writer);
}

#[test]
fn worker_verify_cut_returns_full_and_cancelled_reports() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let f = Fixture::new();
    let _writer = store_file(&paths::store_file(&f.root, "one"));
    let (_server, endpoint) = worker(&f.root);
    let request = with_field(args("one", BINDING), "cut", SdkValue::text("verify"));
    let complete = ask(&endpoint, request.clone()).unwrap();
    assert_eq!(complete.get_text("status"), Some("ok"), "{complete:?}");
    let flag = AtomicBool::new(true);
    let start = Instant::now();
    let partial = diagnostic_connect(&endpoint, start + Duration::from_secs(1))
        .unwrap()
        .verify_store(request, &flag, &mut |_| {
            flag.store(true, Ordering::Relaxed);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        partial.get_text("status"),
        Some("not_checked"),
        "{partial:?}"
    );
    assert!(start.elapsed() < Duration::from_secs(1));
}

/// Ephemeral-AI-Lab/layerfs#749: the manifest a worker's Sandboxes read is
/// the record under the worker's root, complete or not.
#[test]
fn a_worker_answers_a_project_s_manifest_as_its_sandboxes_read_it() {
    use layerfs_store::data::project::init::sqlite::{add_project, ProjectAdd};
    let f = Fixture::new();
    match layerfs_store::backend::sqlite::create::create(&f.root, "two", None) {
        Ok(_) => {}
        Err(refusal) if refusal.code == "Unsupported" => {
            eprintln!("NOT_RUN: unsupported Store filesystem: {refusal:?}");
            return;
        }
        Err(refusal) => panic!("{refusal:?}"),
    }
    let source = f.root.join("source");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("a.txt"), b"hello\n").unwrap();
    add_project(&ProjectAdd {
        home: f.root.clone(),
        store: layerfs_home::names::StoreName::parse("two").unwrap(),
        name: "app".to_owned(),
        source,
        timeout_ms: Some(60_000),
        store_record: None,
    })
    .unwrap();
    layerfs_store::admin::open::close::close_idle(Duration::ZERO);
    let (_server, endpoint) = worker(&f.root);
    let manifest = |project: &str| {
        let asked = with_field(args("two", BINDING), "project", SdkValue::text(project));
        let answer = ask(&endpoint, asked).unwrap();
        let state = answer.get("manifest").cloned().unwrap_or_default();
        state.get_text("state").unwrap_or("").to_owned()
    };
    assert_eq!(manifest("app"), "complete");
    assert_eq!(manifest("ghost"), "missing");
    // the record an older worker Init left: no manifest, no installed
    let path = paths::project_record(&f.root, "two", "app");
    let Some(SdkValue::Map(fields)) = read_record(&path).unwrap() else {
        panic!("project app's record")
    };
    let kept: Vec<_> = (fields.into_iter())
        .filter(|(name, _)| name != "manifest" && name != "installed")
        .collect();
    write_entity(&path, &SdkValue::Map(kept)).unwrap();
    assert_eq!(manifest("app"), "incomplete");
}
