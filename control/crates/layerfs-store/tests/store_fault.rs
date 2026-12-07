//! Injected-panic recovery tests for `layerfs-store` (#214), compiled only
//! when the `store-fault` feature is enabled:
//! `cargo test -p layerfs-store --features store-fault --test store_fault`
#![cfg(feature = "store-fault")]

use layerfs_home::disk::{self, paths, read_record, write_entity, write_record};
use layerfs_home::record::intent::Standing;
use layerfs_home::reply::events::Events;
use layerfs_home::reply::state::{Reason, State};
use layerfs_machine::route::{read_frame, write_frame, Hello};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store::admin::fault::{
    arm, clear_reaper_failure, reaper_failure, set_reaper_idle, wake_reaper, FaultPoint,
};
use layerfs_store::admin::maintenance::upgrade::upgrade;
use layerfs_store::admin::open::{args::OpenArgs, cache, lease};
use layerfs_store::admin::record::store::StoreRecord;
use layerfs_store::backend::sqlite::create::create as create_store;
use layerfs_store::backup::jobs::create::{create as backup_create, BackupCreate};
use layerfs_store::backup::jobs::restore::restore as backup_restore;
use layerfs_store::{Related, StoreUsers};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

static TEST_SERIAL: Mutex<()> = Mutex::new(());
static NEXT: AtomicU64 = AtomicU64::new(0);

struct TempHome(PathBuf);

impl TempHome {
    fn new(tag: &str) -> Option<Self> {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "layerfs-store-fault-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        disk::open(&dir).unwrap();
        Some(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct TestUsers;

impl StoreUsers for TestUsers {
    fn related(&self) -> Related {
        Related {
            store_idle: |_, _| Ok(()),
            store_idle_except: None,
            can_remove_project: |_, _| Ok(()),
        }
    }

    fn machine_state(&self, _: &Path, _: &str) -> Result<State, SdkRefusal> {
        Ok(State::Ready)
    }

    fn sandboxes_on(&self, _: &Path, _: &str) -> Result<Vec<String>, SdkRefusal> {
        Ok(Vec::new())
    }

    fn store_idle_on(&self, _: &Path, _: &str, _: &str) -> Result<(), SdkRefusal> {
        Ok(())
    }

    fn nameless_fix(&self, _: &Path, _: &str, refusal: SdkRefusal) -> SdkRefusal {
        let _ = Reason::Missing;
        refusal
    }
}

fn create_local_store(home: &Path, name: &str) -> bool {
    match create_store(home, name, None) {
        Ok(_) => true,
        Err(refusal) if refusal.message.contains("does not carry SQLite locks") => {
            eprintln!("NOT RUN: this filesystem cannot hold a directly opened Store: {refusal:?}");
            false
        }
        Err(refusal) => panic!("store.create {name}: {refusal:?}"),
    }
}

#[test]
fn reaper_survives_tick_panic_and_closes_later_idle_stores() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(temp) = TempHome::new("reaper") else {
        return;
    };
    let home = temp.path();
    if !create_local_store(home, "reaper_a") || !create_local_store(home, "reaper_b") {
        return;
    }

    let _idle = set_reaper_idle(Duration::from_millis(5));
    clear_reaper_failure();

    let lease_a = lease::hold(home, "reaper_a").unwrap();
    let args_a = OpenArgs {
        home: Some(home.to_path_buf()),
        store: Some("reaper_a".to_owned()),
        store_path: Some(paths::store_file(home, "reaper_a").display().to_string()),
        ..OpenArgs::default()
    };

    cache::hold(&args_a, Some(lease_a)).unwrap();
    {
        let _guard = arm(FaultPoint::ReaperTick);
        std::thread::sleep(Duration::from_millis(15));
        wake_reaper();

        let deadline = Instant::now() + Duration::from_secs(5);
        while reaper_failure().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let failure = reaper_failure().expect("reaper tick failure must be recorded");
    assert!(
        failure.contains("store cache") && failure.contains("ReaperTick"),
        "unexpected failure: {failure}"
    );

    // Open a second idle Store and verify the same background reaper closes it.
    let lease_b = lease::hold(home, "reaper_b").unwrap();
    let args_b = OpenArgs {
        home: Some(home.to_path_buf()),
        store: Some("reaper_b".to_owned()),
        store_path: Some(paths::store_file(home, "reaper_b").display().to_string()),
        ..OpenArgs::default()
    };
    cache::hold(&args_b, Some(lease_b)).unwrap();
    assert!(lease::held_here(home, "reaper_b"));

    std::thread::sleep(Duration::from_millis(20));
    wake_reaper();
    let deadline = Instant::now() + Duration::from_secs(5);
    while (lease::held_here(home, "reaper_a") || lease::held_here(home, "reaper_b"))
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!lease::held_here(home, "reaper_a"));
    assert!(
        !lease::held_here(home, "reaper_b"),
        "reaper must continue closing idle Stores after a prior tick panic"
    );
}

#[test]
fn worker_upgrade_panic_stops_watcher_and_leaves_unresolved() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(temp) = TempHome::new("worker-upgrade") else {
        return;
    };
    let home = temp.path();
    if !create_local_store(home, "shop") {
        return;
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let cancel_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let stop_srv = stop.clone();
    let cancel_count_srv = cancel_count.clone();
    let server = std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let mut held = Vec::new();
        while !stop_srv.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = read_frame(&mut stream);
                    let _ = write_frame(&mut stream, &Hello::own().to_frame());
                    if let Ok(Some(req)) = read_frame(&mut stream) {
                        if req.get_text("op") == Some("store.upgrade") {
                            let progress = SdkValue::map([(
                                "event",
                                SdkValue::map([(
                                    "progress",
                                    SdkValue::map([("phase", SdkValue::text("check"))]),
                                )]),
                            )]);
                            let _ = write_frame(&mut stream, &progress);
                        } else if req.get_text("op") == Some("store.cancel") {
                            // Hold CANCEL_OP open without replying so a blocking
                            // scoped watcher would hang when the main call unwinds.
                            cancel_count_srv.fetch_add(1, Ordering::AcqRel);
                        }
                    }
                    held.push(stream);
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    write_record(
        &paths::machine_record(home, "box"),
        &SdkValue::map([
            ("name", SdkValue::text("box")),
            ("platform", SdkValue::text("lima")),
            ("vm_name", SdkValue::text("layerfs-00000000-box")),
        ]),
    )
    .unwrap();
    write_record(
        &paths::worker_record(home, "box"),
        &SdkValue::map([
            ("address", SdkValue::text(address.to_string())),
            ("secret", SdkValue::text("k")),
        ]),
    )
    .unwrap();
    let record_path = paths::store_record(home, "shop");
    let record = read_record(&record_path).unwrap().unwrap();
    write_record(
        &record_path,
        &disk::with_field(record, "machine", SdkValue::text("box")),
    )
    .unwrap();

    // Case 1: panic inside scope before worker RPC finishes.
    let cancel = AtomicBool::new(false);
    let outcome = {
        let _guard = arm(FaultPoint::WorkerUpgrade);
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut sink = |_| {};
            let mut events = Events::new(&mut sink);
            upgrade(home, &mut events, "shop", &cancel)
        }))
    };
    assert!(
        outcome.is_err(),
        "expected injected panic in worker upgrade scope"
    );

    // Case 2: adopt unresolved op, set cancel once the first progress event arrives,
    // wait until the watcher dispatches a stalled CANCEL_OP RPC, then panic inside
    // events.event so the scope must unwind without blocking on the cancel socket.
    let cancel_stalled = AtomicBool::new(false);
    let started = Instant::now();
    let stalled_outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut sink = |event: SdkValue| {
            if event.get("progress").is_some() {
                cancel_stalled.store(true, Ordering::SeqCst);
                let deadline = Instant::now() + Duration::from_secs(2);
                while cancel_count.load(Ordering::Acquire) < 1 && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                assert!(
                    cancel_count.load(Ordering::Acquire) >= 1,
                    "watcher must dispatch store.cancel"
                );
                panic!("simulated events sink panic while cancel RPC is stalled");
            }
        };
        let mut events = Events::new(&mut sink);
        upgrade(home, &mut events, "shop", &cancel_stalled)
    }));
    assert!(
        stalled_outcome.is_err(),
        "expected panic from progress sink while cancel RPC stalled"
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "scope must not block on stalled store.cancel RPC ({:?})",
        started.elapsed()
    );

    // Case 3: set cancel after first progress and panic immediately without waiting for
    // the watcher; the watcher must still dispatch store.cancel instead of exiting early
    // on `done` while leaving the operation unresolved.
    let cancel_race = AtomicBool::new(false);
    let race_started = Instant::now();
    let race_outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut sink = |event: SdkValue| {
            if event.get("progress").is_some() {
                cancel_race.store(true, Ordering::SeqCst);
                panic!("simulated immediate panic right after setting cancel");
            }
        };
        let mut events = Events::new(&mut sink);
        upgrade(home, &mut events, "shop", &cancel_race)
    }));
    assert!(
        race_outcome.is_err(),
        "expected panic immediately after setting cancel"
    );
    assert!(
        race_started.elapsed() < Duration::from_secs(3),
        "scope must not block on stalled store.cancel RPC ({:?})",
        race_started.elapsed()
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    while cancel_count.load(Ordering::Acquire) < 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        cancel_count.load(Ordering::Acquire) >= 2,
        "watcher must still dispatch store.cancel when cancel and panic race"
    );
    stop.store(true, Ordering::Release);
    let _ = server.join();

    let after = StoreRecord::of(home, "shop").unwrap();
    let held = after
        .op()
        .expect("interrupted upgrade leaves unresolved op");
    assert_eq!(held.standing(), Standing::Unresolved);
    assert!(after.unblocked().is_err());
}

fn spawn_mock_bucket() -> (
    String,
    std::sync::Arc<AtomicBool>,
    std::thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let stop_srv = stop.clone();
    let handle = std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        while !stop_srv.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut request_line = String::new();
                    let _ = reader.read_line(&mut request_line);
                    let mut content_len = 0usize;
                    let mut line = String::new();
                    while reader.read_line(&mut line).unwrap_or(0) > 0 {
                        if line == "\r\n" || line == "\n" {
                            break;
                        }
                        if let Some((k, v)) = line.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                        line.clear();
                    }
                    if content_len > 0 {
                        let mut body = vec![0u8; content_len];
                        let _ = reader.read_exact(&mut body);
                    }
                    let response = if request_line.starts_with("PUT ") {
                        "HTTP/1.1 200 OK\r\nETag: \"mock-etag\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    } else {
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    };
                    let _ = stream.write_all(response.as_bytes());
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    (endpoint, stop, handle)
}

#[test]
fn backup_create_and_restore_transfer_panics_end_intents() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(temp) = TempHome::new("backup") else {
        return;
    };
    let home = temp.path();
    if !create_local_store(home, "shop") {
        return;
    }

    let (endpoint, stop, server) = spawn_mock_bucket();
    layerfs_store::backup::secret::write(home, "archive", "mock-secret-key").unwrap();
    let bucket_record = SdkValue::map([
        ("name", SdkValue::text("archive")),
        ("provider", SdkValue::text("minio")),
        ("endpoint", SdkValue::text(&endpoint)),
        ("bucket", SdkValue::text("bkt")),
        ("prefix", SdkValue::text("p")),
        ("region", SdkValue::text("us-east-1")),
        ("access_key", SdkValue::text("mock-access-key")),
    ]);
    write_entity(&paths::bucket_record(home, "archive"), &bucket_record).unwrap();

    // 1. backup.create panicking during transfer does not resume_unwind and ends op.
    let create_req = BackupCreate {
        store: "shop".to_owned(),
        bucket: "archive".to_owned(),
        file: None,
    };
    let create_result = {
        let _guard = arm(FaultPoint::BackupTransfer);
        let mut sink = |_| {};
        let mut events = Events::new(&mut sink);
        backup_create(home, &mut events, &create_req)
    };
    let create_refusal = create_result.expect_err("panicking backup.create must answer an error");
    assert_eq!(create_refusal.code, "Failed", "{create_refusal:?}");
    let after_create = StoreRecord::of(home, "shop").unwrap();
    assert!(
        after_create.op().is_none(),
        "backup.create op must end on transfer panic: {:?}",
        after_create.op()
    );
    assert!(after_create.unblocked().is_ok());

    // 2. backup.create panicking AFTER ended::sending preserves Unknown custody.
    let uncertain_result = {
        let _guard = arm(FaultPoint::BackupTransferAfterSending);
        let mut sink = |_| {};
        let mut events = Events::new(&mut sink);
        backup_create(home, &mut events, &create_req)
    };
    let uncertain_refusal =
        uncertain_result.expect_err("post-sending transfer panic must answer Unknown");
    assert_eq!(uncertain_refusal.code, "Unknown", "{uncertain_refusal:?}");
    let after_uncertain = StoreRecord::of(home, "shop").unwrap();
    let unresolved = after_uncertain
        .op()
        .expect("post-sending panic leaves op unresolved");
    assert_eq!(unresolved.standing(), Standing::Unresolved);
    assert!(after_uncertain.unheld().is_err());
    layerfs_store::admin::record::intent::clear(home, "shop", &unresolved).unwrap();

    // 3. Complete one real backup.create so the Store carries a valid backup link,
    //    then panic during backup.restore's transfer and verify `op` ends cleanly.
    {
        let mut sink = |_| {};
        let mut events = Events::new(&mut sink);
        backup_create(home, &mut events, &create_req)
            .expect("follow-up backup.create succeeds once fault disarmed");
    }
    let restore_req = BackupCreate {
        store: "shop".to_owned(),
        bucket: "archive".to_owned(),
        file: Some("shop".to_owned()),
    };
    let restore_result = {
        let _guard = arm(FaultPoint::BackupTransfer);
        let mut sink = |_| {};
        let mut events = Events::new(&mut sink);
        backup_restore(home, &mut events, &restore_req, &TestUsers)
    };
    let restore_refusal =
        restore_result.expect_err("panicking backup.restore must answer an error");
    assert_eq!(restore_refusal.code, "Failed", "{restore_refusal:?}");
    let after_restore = StoreRecord::of(home, "shop").unwrap();
    assert!(
        after_restore.op().is_none(),
        "backup.restore op must end on transfer panic: {:?}",
        after_restore.op()
    );
    assert!(after_restore.unblocked().is_ok());

    stop.store(true, Ordering::Release);
    let _ = server.join();
}
