//! Injected-panic recovery tests for `layerfs-store` (#214), compiled only
//! when the `store-fault` feature is enabled:
//! `cargo test -p layerfs-store --features store-fault --test store_fault`
#![cfg(feature = "store-fault")]

use layerfs_home::disk::{self, paths, read_record, write_entity, write_record};
use layerfs_home::record::intent::Standing;
use layerfs_home::reply::events::{Events, Stop};
use layerfs_home::reply::state::{Reason, State};
use layerfs_machine::route::{read_frame, write_frame, Hello};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store::admin::fault::{
    arm, clear_reaper_failure, reaper_failure, set_reaper_idle, wake_reaper, FaultPoint,
};
use layerfs_store::admin::maintenance::upgrade::upgrade;
use layerfs_store::admin::open::{args::OpenArgs, cache, lease};
use layerfs_store::admin::record::store::StoreRecord;
use layerfs_store::admin::status::get::With;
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

#[path = "../../layerfs-machine/tests/support/thread_limit.rs"]
mod thread_limit;

#[path = "store_fault/end_record.rs"]
mod end_record;

#[path = "support/not_run.rs"]
mod not_run;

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

/// Run one real step in a child and stop it at the filesystem boundary,
/// before it can replace the pending proof or unwind its lock guards.
fn kill_copy_step(home: &Path, point: &str) {
    use std::io::ErrorKind;
    use std::os::unix::net::UnixListener;
    use std::os::unix::process::ExitStatusExt;
    use std::process::Command;
    use std::time::{Duration, Instant};

    let path = home.join("gate");
    let gate = UnixListener::bind(&path).unwrap();
    gate.set_nonblocking(true).unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "interrupted_copy_cleanup_requires_the_original_files",
        ])
        .env("LAYERFS_STAGE_GATE", &path)
        .env("LAYERFS_STAGE_POINT", point)
        .env("COPY_STEP_HOME", home)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let stream = loop {
        match gate.accept() {
            Ok((stream, _)) => break stream,
            Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                assert!(child.try_wait().unwrap().is_none(), "child exited early");
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("missing {point}: {e}");
            }
        }
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let result = reader.read_line(&mut line);
    child.kill().unwrap();
    assert_eq!(child.wait().unwrap().signal(), Some(9));
    result.unwrap();
    assert_eq!(line.trim(), point);
}

fn copy_step_child() {
    use layerfs_store::backend::sqlite::step_request::{StepFrame, StoreStep};
    let Some(home) = std::env::var_os("COPY_STEP_HOME") else {
        return;
    };
    let frame = match std::env::var("LAYERFS_STAGE_POINT").unwrap().as_str() {
        "store.move:ProofPrepared" => {
            let home = Path::new(&home);
            let mut snapshot = StepFrame::on("src", StoreStep::Snapshot);
            snapshot.store_record = Some(StoreRecord::of(home, "src").unwrap().to_record().clone());
            let info =
                layerfs_store::backend::sqlite::step_run::run(home, &snapshot.placement("move"))
                    .unwrap();
            StepFrame::on(
                "dst",
                StoreStep::Verify {
                    bytes: Some(
                        std::fs::metadata(paths::store_file(home, "src"))
                            .unwrap()
                            .len() as i64,
                    ),
                    sha256: info.get_text("sha256").map(str::to_owned),
                    heads: info.get_text("heads").map(str::to_owned),
                },
            )
            .placement("move")
        }
        "store.move:CopyRenamed" => StepFrame::on("dst", StoreStep::Install).placement("move"),
        "store.move:SidecarRemoved" => StepFrame::on("src", StoreStep::Retire).placement("retire"),
        other => panic!("unexpected step {other}"),
    };
    let answer = layerfs_store::backend::sqlite::step_run::run(Path::new(&home), &frame);
    panic!("step ended before the kill: {answer:?}");
}

#[test]
fn interrupted_copy_cleanup_requires_the_original_files() {
    copy_step_child();
    use layerfs_store::backend::sqlite::step_request::{StepFrame, StoreStep};
    use layerfs_store::backend::sqlite::step_run::run;
    use std::fs;

    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for (replace, verifying) in [(false, false), (true, false), (false, true)] {
        let Some(temp) = TempHome::new("rename") else {
            return;
        };
        let home = temp.path();
        if !create_local_store(home, "src") {
            return;
        }
        let source = paths::store_file(home, "src");
        let target = paths::store_file(home, "dst");
        let mut snapshot = StepFrame::on("src", StoreStep::Snapshot);
        snapshot.store_record = Some(StoreRecord::of(home, "src").unwrap().to_record().clone());
        let info = run(home, &snapshot.placement("move")).unwrap();
        let step = |op| run(home, &StepFrame::on("dst", op).placement("move"));
        let bytes = fs::read(&source).unwrap();
        let len = bytes.len() as i64;
        step(StoreStep::Write { offset: 0, bytes }).unwrap();
        if verifying {
            kill_copy_step(home, "store.move:ProofPrepared");
            let incoming = target.with_extension("sqlite.incoming");
            assert!(incoming.exists() && !target.exists());
            // Also model a short overwrite of the first slot.
            let lock = paths::store_steps_lock(home, "dst");
            let mut proof = fs::read(&lock).unwrap();
            assert_eq!(proof.len(), 64);
            proof[..16].fill(0);
            fs::write(lock, proof).unwrap();
            step(StoreStep::Retire).unwrap();
            assert!(!incoming.exists() && source.exists());
            continue;
        }
        step(StoreStep::Verify {
            bytes: Some(len),
            sha256: info.get_text("sha256").map(str::to_owned),
            heads: info.get_text("heads").map(str::to_owned),
        })
        .unwrap();
        kill_copy_step(home, "store.move:CopyRenamed");
        assert!(target.is_file());
        if replace {
            fs::rename(&target, target.with_extension("saved")).unwrap();
            fs::copy(&source, &target).unwrap();
            assert_eq!(step(StoreStep::Retire).unwrap_err().code, "Conflict");
            assert_eq!(fs::read(&target).unwrap(), fs::read(&source).unwrap());
        } else {
            step(StoreStep::Retire).unwrap();
            assert!(!target.exists());
        }
        assert!(source.exists());
    }
}

#[test]
fn interrupted_retirement_checks_every_remaining_sidecar() {
    use layerfs_store::backend::sqlite::step_request::{StepFrame, StoreStep};
    use layerfs_store::backend::sqlite::step_run::run;
    use std::fs;

    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for replace in [false, true] {
        let Some(temp) = TempHome::new("unlink") else {
            return;
        };
        let home = temp.path();
        if !create_local_store(home, "src") {
            return;
        }
        let file = paths::store_file(home, "src");
        let wal = file.with_extension("sqlite-wal");
        let shm = file.with_extension("sqlite-shm");
        fs::write(&wal, []).unwrap();
        fs::write(&shm, []).unwrap();
        let mut prepare = StepFrame::on("src", StoreStep::PrepareRemove);
        prepare.store_record = Some(StoreRecord::of(home, "src").unwrap().to_record().clone());
        run(home, &prepare.placement("retire")).unwrap();
        let retire = || {
            run(
                home,
                &StepFrame::on("src", StoreStep::Retire).placement("retire"),
            )
        };
        kill_copy_step(home, "store.move:SidecarRemoved");
        assert!(!wal.exists() && file.exists() && shm.exists());
        if replace {
            fs::write(&shm, b"foreign").unwrap();
            assert_eq!(retire().unwrap_err().code, "Conflict");
            assert_eq!(fs::read(&shm).unwrap(), b"foreign");
            assert!(file.exists());
        } else {
            retire().unwrap();
            assert!(!file.exists() && !shm.exists());
        }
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
                        if req.get_text("op") == Some("store.upgrade_fenced") {
                            let progress = SdkValue::map([(
                                "event",
                                SdkValue::map([(
                                    "progress",
                                    SdkValue::map([("phase", SdkValue::text("check"))]),
                                )]),
                            )]);
                            let _ = write_frame(&mut stream, &progress);
                        } else if req.get_text("op") == Some("store.format") {
                            let section = SdkValue::map([
                                ("status", SdkValue::text("outdated")),
                                ("guarded", SdkValue::Bool(true)),
                            ]);
                            let _ = write_frame(&mut stream, &SdkValue::map([("value", section)]));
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

    // Case 1: the fault point fires before `dispatched`, so the panic unwinds
    // the run without leaving this upgrade's `op` in the record.
    let started_ms = layerfs_home::disk::now_ms();
    let before = StoreRecord::of(home, "shop").unwrap();
    let outcome = {
        let _guard = arm(FaultPoint::WorkerUpgrade);
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut sink = |_| {};
            let mut events = Events::new(&mut sink);
            upgrade(home, &mut events, "shop")
        }))
    };
    assert!(
        outcome.is_err(),
        "expected injected panic in worker upgrade scope"
    );
    let after_first = StoreRecord::of(home, "shop").unwrap();
    assert!(
        after_first.op().is_none(),
        "a panic before dispatch leaves no op: {:?}",
        after_first.op()
    );
    assert_eq!(
        after_first.field(layerfs_store::admin::record::store::LAST_OP),
        before.field(layerfs_store::admin::record::store::LAST_OP),
        "a panic before dispatch writes no last_op"
    );

    // Case 2: a second upgrade's op is left unresolved by the sink panic, and the
    // watcher's stalled CANCEL_OP must not hold the run's scope on the way out.
    let cancel_stalled = std::sync::Arc::new(AtomicBool::new(false));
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
        let mut events = Events::with_stop(
            &mut sink,
            Stop::from_flag(std::sync::Arc::clone(&cancel_stalled)),
        );
        upgrade(home, &mut events, "shop")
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
    let cancel_race = std::sync::Arc::new(AtomicBool::new(false));
    let race_started = Instant::now();
    let race_outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut sink = |event: SdkValue| {
            if event.get("progress").is_some() {
                cancel_race.store(true, Ordering::SeqCst);
                panic!("simulated immediate panic right after setting cancel");
            }
        };
        let mut events = Events::with_stop(
            &mut sink,
            Stop::from_flag(std::sync::Arc::clone(&cancel_race)),
        );
        upgrade(home, &mut events, "shop")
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
    // The previous run was settled from its format before dispatching
    // case 3. Its successor is now unresolved and does not block leases.
    let after = StoreRecord::of(home, "shop").unwrap();
    let held = after
        .op()
        .expect("the sink panic after the worker began leaves the upgrade's op");
    assert_eq!(held.name(), "store.upgrade");
    assert_eq!(held.phase(), "commit");
    assert_eq!(held.standing(), Standing::Unresolved);
    assert!(held.uncertain(), "{held:?}");
    assert!(after.unblocked().is_ok(), "a dead op refuses no lease");
    assert!(after.unheld().is_ok(), "a dead op refuses no operation");
    assert!(
        layerfs_store::admin::status::state::held(&after).is_none(),
        "a dead upgrade reads ready, not busy"
    );
    let id = held.id().to_owned();
    assert!(!id.is_empty(), "the unresolved op has an id");

    // A lease cannot read the worker's format. Keep the evidence until
    // the next write can establish that the database is still outdated.
    let lease = lease::hold(home, "shop").expect("a dead op refuses no lease");
    drop(lease);
    let kept = StoreRecord::of(home, "shop").unwrap();
    assert_eq!(kept.op().unwrap().id(), id);
    use layerfs_store::admin::record::leftovers::{clean, Caller};
    clean(home, "shop", Caller::before(TestUsers.related()), None).unwrap();
    stop.store(true, Ordering::Release);
    let _ = server.join();
    let settled = StoreRecord::of(home, "shop").unwrap();
    assert!(settled.op().is_none(), "{:?}", settled.op());
    let last = settled
        .field(layerfs_store::admin::record::store::LAST_OP)
        .expect("the dead upgrade settles into last_op");
    assert_eq!(last.get_text("name"), Some("store.upgrade"));
    assert_eq!(last.get_text("phase"), Some("commit"));
    assert_eq!(last.get_text("outcome"), Some("stopped"));
    let at = last.get_int("at").expect("last_op records when it settled");
    assert!(
        at >= started_ms && at <= layerfs_home::disk::now_ms(),
        "last_op is this run's, not an older one: {at} not in {started_ms}.."
    );
}

/// A worker upgrade whose cancel sender the OS refuses to start
/// (layerfs-project#213): the call answers `Unavailable` before any
/// `store.upgrade` request goes out, and the record holds no op for it
/// (#225 step 4 admits the sender before the request).
///
/// `upgrade` starts no thread before that sender, so under
/// `thread_limit`'s kernel refusal the sender's start is the one refused.
#[test]
fn worker_upgrade_whose_cancel_sender_did_not_start_sends_no_request() {
    const ENTRY: &str = "worker_upgrade_whose_cancel_sender_did_not_start_sends_no_request";
    if let Some(copy) = thread_limit::copy("upgrade-cancel") {
        return upgrade_copy(copy);
    }
    let token = std::env::temp_dir().join(format!(
        "layerfs-store-fault-threads-{}",
        std::process::id()
    ));
    let Some(mut parent) = thread_limit::Parent::start("upgrade-cancel", ENTRY, &token) else {
        eprintln!("NOT_RUN thread_limit: only Linux, through prlimit, denies a copy its threads");
        return;
    };
    parent.deny();
    let line = parent.limited();
    assert_eq!(
        line,
        "code=Unavailable sent=0 op=none last=false \
         message=the upgrade's cancel sender did not start (Resource temporarily unavailable \
         (os error 11)); no upgrade request was sent",
        "{line}"
    );
    assert_eq!(parent.restored(), "outcome=upgraded sent=1 op=none");
    parent.finish();
    let _ = std::fs::remove_dir_all(&token);
}

/// In the copy: the upgrade refused under the limit, then the same once the
/// limit is gone, each as the test's one line.
fn upgrade_copy(copy: thread_limit::Copy) {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(temp) = TempHome::new("thread-limit") else {
        return;
    };
    let home = temp.path();
    if !create_local_store(home, "shop") {
        return;
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let requests = std::sync::Arc::new(AtomicU64::new(0));
    let served = requests.clone();
    let (stop, stopped) = std::sync::mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let mut held = Vec::new();
        loop {
            if stopped.try_recv().is_ok() {
                return;
            }
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = read_frame(&mut stream);
                    let _ = write_frame(&mut stream, &Hello::own().to_frame());
                    if let Ok(Some(req)) = read_frame(&mut stream) {
                        if req.get_text("op") == Some("store.upgrade_fenced") {
                            served.fetch_add(1, Ordering::AcqRel);
                            let progress = SdkValue::map([(
                                "event",
                                SdkValue::map([(
                                    "progress",
                                    SdkValue::map([("phase", SdkValue::text("check"))]),
                                )]),
                            )]);
                            let _ = write_frame(&mut stream, &progress);
                            let done = SdkValue::map([(
                                "value",
                                SdkValue::map([("outcome", SdkValue::text("upgraded"))]),
                            )]);
                            let _ = write_frame(&mut stream, &done);
                        }
                    }
                    held.push(stream);
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => return,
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
    let said = |outcome: Result<SdkValue, SdkRefusal>| {
        let sent = requests.load(Ordering::Acquire);
        let op = StoreRecord::of(home, "shop").unwrap().op();
        let op = op.map_or_else(
            || "none".to_owned(),
            |op| format!("{}/{}", op.name(), op.phase()),
        );
        match outcome {
            Ok(answer) => format!(
                "outcome={} sent={sent} op={op}",
                answer.get_text("outcome").unwrap_or("?")
            ),
            Err(refusal) => {
                let last = StoreRecord::of(home, "shop")
                    .unwrap()
                    .field(layerfs_store::admin::record::store::LAST_OP)
                    .is_some();
                format!(
                    "code={} sent={sent} op={op} last={last} message={}",
                    refusal.code, refusal.message
                )
            }
        }
    };
    let mut sink = |_| {};
    let mut events = Events::new(&mut sink);
    copy.ready();
    copy.limited(said(upgrade(home, &mut events, "shop")));
    let mut events = Events::new(&mut sink);
    copy.restored(said(upgrade(home, &mut events, "shop")));
    let _ = stop.send(());
    let _ = server.join();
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

    // 2. backup.create panicking AFTER ended::sending preserves Unknown custody:
    //    the op stays unowned (`Unresolved`) and refuses nothing. The next call
    //    that takes the record for an operation settles it into `last_op` with
    //    the attempt it never learned the outcome of.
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
    assert_eq!(unresolved.name(), "backup.create");
    assert_eq!(unresolved.phase(), "upload");
    assert_eq!(unresolved.standing(), Standing::Unresolved);
    assert!(unresolved.uncertain(), "{unresolved:?}");
    assert!(
        after_uncertain.unblocked().is_ok(),
        "a dead op refuses no lease"
    );
    assert!(
        after_uncertain.unheld().is_ok(),
        "a dead op refuses no operation"
    );
    let id = unresolved.id().to_owned();
    // A read that does not take the record for an operation leaves the op in
    // place: neither `store.get` nor its live read settles it (R4).
    let machines = |_: &Path, _: &str| Ok(State::Ready);
    let mut sink = |_| {};
    let mut events = Events::new(&mut sink);
    let mut get = |with| {
        layerfs_store::admin::status::get::get(home, &mut events, "shop", with, &machines).unwrap()
    };
    get(With::default());
    get(With {
        live: true,
        ..With::default()
    });
    let unread = StoreRecord::of(home, "shop").unwrap();
    assert_eq!(
        unread
            .op()
            .map(|op| (op.id().to_owned(), op.phase().to_owned())),
        Some((id.clone(), "upload".to_owned())),
        "a read does not settle the dead op"
    );
    let lease = lease::hold(home, "shop").expect("a dead op refuses no lease");
    drop(lease);
    let pending = StoreRecord::of(home, "shop").unwrap();
    assert_eq!(pending.to_record(), unread.to_record());
    layerfs_store::admin::record::settle::settle_dead(home, "shop").unwrap();
    let settled = StoreRecord::of(home, "shop").unwrap();
    assert!(settled.op().is_none(), "{:?}", settled.op());
    let last = settled
        .field(layerfs_store::admin::record::store::LAST_OP)
        .expect("the dead backup.create settles into last_op");
    assert_eq!(last.get_text("name"), Some("backup.create"));
    assert_eq!(last.get_text("phase"), Some("upload"));
    assert_eq!(last.get_text("outcome"), Some("stopped"));
    let attempt = settled
        .link("archive")
        .and_then(|link| link.to_record().get("attempt").cloned())
        .expect("the settled create records what it tried");
    assert_eq!(attempt.get_text("call"), Some("backup"));
    assert_eq!(
        attempt.get_text("error"),
        Some("its outcome is not known: its process ended in phase upload")
    );
    // The staged snapshot is gone, so the record keeps no leftover for this op.
    assert!(
        settled.leftovers().iter().all(|left| left.by != id),
        "no leftover for an op that unstaged: {:?}",
        settled.leftovers()
    );
    let mut staged = paths::store_file(home, "shop").into_os_string();
    staged.push(".backup");
    assert!(
        !Path::new(&staged).exists(),
        "the staged snapshot is gone: {}",
        Path::new(&staged).display()
    );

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

/// Clears the stage gate this process carries when dropped.
struct StageGate;

impl Drop for StageGate {
    fn drop(&mut self) {
        std::env::remove_var(layerfs_store::admin::stage::gate::GATE_ENV);
        std::env::remove_var(layerfs_store::admin::stage::gate::POINT_ENV);
    }
}

/// #373 B5: a dead `backup.restore` is decided outside every lock and
/// written under the home lock. A project entry claimed between the two (at
/// the stage point `backup.restore:SettleDecided`, by a live Init of this
/// process) is read again under the lock: a write call's settle (here a
/// maintenance call's cleanup) refuses `Busy`, the claim stays and so does
/// the restore's `op`. Before the fix the write removed every entry the
/// decision had not seen.
#[test]
fn a_restore_settle_reads_project_entries_again_under_the_home_lock() {
    late_entry(false);
}

#[test]
fn restore_recovery_preserves_an_entry_completed_after_the_catalog_read() {
    late_entry(true);
}

fn late_entry(completed: bool) {
    use layerfs_store::admin::record::leftovers::{clean, Caller};
    use layerfs_store::admin::stage::gate::{GATE_ENV, POINT_ENV};
    use layerfs_store::data::project::record::intent::claim;
    use layerfs_store::data::project::record::project::ProjectRecord;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::net::UnixListener;

    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(temp) = TempHome::new("restore-settle") else {
        return;
    };
    let home = temp.path().to_path_buf();
    if !create_local_store(&home, "shop") {
        return;
    }
    let installed = std::fs::metadata(paths::store_file(&home, "shop")).unwrap();
    let staged = SdkValue::map([
        ("dev", SdkValue::text(installed.dev().to_string())),
        ("ino", SdkValue::text(installed.ino().to_string())),
    ]);
    let args = SdkValue::map([
        ("bucket", SdkValue::text("b1")),
        ("file", SdkValue::text("shop")),
        ("staged", staged),
    ]);
    let op = SdkValue::map([
        ("id", SdkValue::text("op-restore-dead")),
        ("name", SdkValue::text("backup.restore")),
        ("phase", SdkValue::text("install")),
        ("args", args),
        ("owner", SdkValue::map([("pid", SdkValue::Int(99_999_999))])),
        ("started", SdkValue::Int(1)),
        ("updated", SdkValue::Int(1)),
        ("uncertain", SdkValue::Bool(true)),
    ]);
    let record = StoreRecord::of(&home, "shop").unwrap().with("op", op);
    record.write(&home).unwrap();

    // the gate: a short socket path, outside the home
    let socket = std::env::temp_dir().join(format!("b5-gate-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let _gate = StageGate;
    std::env::set_var(GATE_ENV, &socket);
    std::env::set_var(POINT_ENV, "backup.restore:SettleDecided");
    let done = std::sync::Arc::new(AtomicBool::new(false));
    let claimer = {
        let (home, done) = (home.clone(), done.clone());
        std::thread::spawn(move || {
            let until = Instant::now() + Duration::from_secs(30);
            while !done.load(Ordering::Acquire) && Instant::now() < until {
                let mut parked = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(e) => panic!("gate accept: {e}"),
                };
                parked.set_nonblocking(false).unwrap();
                parked
                    .set_read_timeout(Some(Duration::from_secs(30)))
                    .unwrap();
                let mut point = String::new();
                BufReader::new(&parked).read_line(&mut point).unwrap();
                assert_eq!(point.trim(), "backup.restore:SettleDecided");
                // between the decision and its write, an Init claims a
                // project the restored Store does not hold
                claim(&home, "shop", "late", "check").unwrap();
                if completed {
                    let _home = layerfs_home::lock::home::take(&home).unwrap();
                    ProjectRecord::initialised("shop", "late", SdkValue::Int(42))
                        .write(&home)
                        .unwrap();
                }
                parked.write_all(b"g").unwrap();
                return true;
            }
            false
        })
    };
    let settled = clean(&home, "shop", Caller::before(TestUsers.related()), None);
    done.store(true, Ordering::Release);
    let parked = claimer.join().unwrap();
    let _ = std::fs::remove_file(&socket);
    assert!(
        parked,
        "the settle never reached backup.restore:SettleDecided"
    );

    let refusal = settled.expect_err("the settle removed an entry claimed after its decision");
    assert_eq!(refusal.code, "Busy", "{refusal:?}");
    let entry = ProjectRecord::read(&home, "shop", "late").unwrap();
    let entry = entry.expect("preserved late entry");
    if completed {
        assert_eq!(entry.to_record().get_int("stack"), Some(42));
        assert!(entry.op().is_none());
    } else {
        assert!(entry.op().is_some_and(|op| op.mine()));
    }
    let record = StoreRecord::of(&home, "shop").unwrap();
    assert_eq!(
        record.op().map(|op| op.id().to_owned()).as_deref(),
        Some("op-restore-dead"),
        "{:?}",
        record.to_record()
    );
}
