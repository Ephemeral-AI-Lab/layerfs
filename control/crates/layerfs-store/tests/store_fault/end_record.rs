//! Ends of Store operations that could not be written (layerfs-project#373:
//! B3, B4, B6, N4, N9, N11). A test of a Store lock held past its bound
//! shortens the bound with `set_store_lock_wait`, never the product's wait.
use super::*;
use layerfs_home::lock::entity::EntityLock;
use layerfs_store::admin::fault::set_store_lock_wait;
use layerfs_store::admin::maintenance::compact::compact;
use layerfs_store::admin::record::leftovers::{clean, Caller};
use layerfs_store::admin::record::settle::settle_dead;
use layerfs_store::admin::record::store::{lock, LAST_OP};
use std::cell::RefCell;
use std::net::TcpStream;
use std::sync::Arc;

fn t(text: &str) -> SdkValue {
    SdkValue::text(text)
}

/// Store `store`'s `last_op`, if any.
fn last_op(home: &Path, store: &str) -> Option<SdkValue> {
    StoreRecord::of(home, store)
        .unwrap()
        .field(LAST_OP)
        .cloned()
}

/// A dead `store.upgrade` `op` (its owner gone) at `phase` on Store
/// `store`'s record.
fn dead_upgrade(home: &Path, store: &str, phase: &str) {
    let path = paths::store_record(home, store);
    let record = read_record(&path).unwrap().unwrap();
    let dead = SdkValue::map([
        ("id", t(&format!("op-dead-upgrade-{phase}"))),
        ("name", t("store.upgrade")),
        ("phase", t(phase)),
        ("args", SdkValue::Null),
        ("owner", SdkValue::map([("pid", SdkValue::Int(99_999_999))])),
        ("started", SdkValue::Int(1)),
        ("updated", SdkValue::Int(1)),
        ("uncertain", SdkValue::Bool(false)),
    ]);
    write_record(&path, &disk::with_field(record, "op", dead)).unwrap();
}

/// The lines of `log/sweep.jsonl`, joined.
fn swept(home: &Path) -> String {
    std::fs::read_to_string(home.join("log").join("sweep.jsonl")).unwrap_or_default()
}

/// A worker progress frame for `phase`.
fn phase_frame(stream: &mut TcpStream, phase: &str) {
    let event = SdkValue::map([(
        "event",
        SdkValue::map([("progress", SdkValue::map([("phase", t(phase))]))]),
    )]);
    let _ = write_frame(stream, &event);
}

/// A worker answer frame.
fn value_frame(stream: &mut TcpStream, value: SdkValue) {
    let _ = write_frame(stream, &SdkValue::map([("value", value)]));
}

/// A worker refusal frame.
fn refused_frame(stream: &mut TcpStream, code: &str, message: &str, detail: SdkValue) {
    let refusal = SdkValue::map([
        ("code", t(code)),
        ("message", t(message)),
        ("detail", detail),
    ]);
    let _ = write_frame(stream, &SdkValue::map([("refused", refusal)]));
}

type Serve = Box<dyn FnMut(&str, &mut TcpStream) + Send>;

/// A worker of machine `box` on loopback: each connection's hello is
/// answered, then `serve` gets its request's op and the stream, which
/// closes when it returns. With `store`, that Store's record names `box`.
struct FakeWorker {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl FakeWorker {
    fn on(home: &Path, store: Option<&str>, mut serve: Serve) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let thread = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            while !stopping.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = read_frame(&mut stream);
                        let _ = write_frame(&mut stream, &Hello::own().to_frame());
                        if let Ok(Some(request)) = read_frame(&mut stream) {
                            let op = request.get_text("op").unwrap_or_default().to_owned();
                            serve(&op, &mut stream);
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        write_record(
            &paths::machine_record(home, "box"),
            &SdkValue::map([
                ("name", t("box")),
                ("platform", t("lima")),
                ("vm_name", t("layerfs-00000000-box")),
            ]),
        )
        .unwrap();
        write_record(
            &paths::worker_record(home, "box"),
            &SdkValue::map([("address", t(&address.to_string())), ("secret", t("k"))]),
        )
        .unwrap();
        if let Some(store) = store {
            let path = paths::store_record(home, store);
            let record = read_record(&path).unwrap().unwrap();
            write_record(&path, &disk::with_field(record, "machine", t("box"))).unwrap();
        }
        FakeWorker {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for FakeWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The phase a progress event names.
fn phase_of(event: &SdkValue) -> Option<String> {
    event
        .get("progress")
        .and_then(|progress| progress.get_text("phase"))
        .map(str::to_owned)
}

/// B4: a dead upgrade that died at its commit point settles by the Store's
/// format. A current Store is the upgraded one: its `op` ends as the run's
/// success would, never `stopped`. One that died before the commit point,
/// or at it on a Store still of an older format, still settles `stopped`.
#[test]
fn a_dead_upgrade_at_its_commit_point_settles_by_the_store_s_format() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(temp) = TempHome::new("b4-local") else {
        return;
    };
    let home = temp.path();
    if !create_local_store(home, "shop") {
        return;
    }
    dead_upgrade(home, "shop", "commit");
    let settled = settle_dead(home, "shop").unwrap().unwrap();
    assert!(settled.op().is_none(), "{:?}", settled.op());
    assert_eq!(
        last_op(home, "shop"),
        None,
        "a committed upgrade never reads stopped"
    );

    // before the commit point nothing changed: stopped, as before
    dead_upgrade(home, "shop", "convert");
    settle_dead(home, "shop").unwrap();
    let last = last_op(home, "shop").expect("a stopped upgrade's last_op");
    assert_eq!(last.get_text("phase"), Some("convert"), "{last:?}");
    assert_eq!(last.get_text("outcome"), Some("stopped"), "{last:?}");

    // at the commit point on a Store still of an older format, here by what
    // its header says: stopped
    let file = paths::store_file(home, "shop");
    layerfs_store::admin::open::close::close(&file).unwrap();
    let mut bytes = std::fs::read(&file).unwrap();
    bytes[60..64].copy_from_slice(&82u32.to_be_bytes());
    std::fs::write(&file, bytes).unwrap();
    dead_upgrade(home, "shop", "commit");
    settle_dead(home, "shop").unwrap();
    let last = last_op(home, "shop").expect("an uncommitted upgrade's last_op");
    assert_eq!(last.get_text("phase"), Some("commit"), "{last:?}");
    assert_eq!(last.get_text("outcome"), Some("stopped"), "{last:?}");
}

/// B4 on a worker: a lease or mount cannot read the format there, so the
/// dead `op` stays for a write call, which reads it through the worker.
#[test]
fn a_dead_worker_upgrade_at_its_commit_point_waits_for_a_write_call() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(temp) = TempHome::new("b4-worker") else {
        return;
    };
    let home = temp.path();
    if !create_local_store(home, "shop") {
        return;
    }
    let _worker = FakeWorker::on(
        home,
        Some("shop"),
        Box::new(|op: &str, stream: &mut TcpStream| {
            if op == "store.format" {
                let section = SdkValue::map([
                    (
                        "version",
                        SdkValue::Int(layerfs_persistence::upgrade::SQLITE_LATEST),
                    ),
                    (
                        "latest",
                        SdkValue::Int(layerfs_persistence::upgrade::SQLITE_LATEST),
                    ),
                    ("status", t("current")),
                    ("guarded", SdkValue::Bool(true)),
                    ("fix", SdkValue::Null),
                ]);
                value_frame(stream, section);
            }
        }),
    );
    dead_upgrade(home, "shop", "commit");
    let kept = settle_dead(home, "shop").unwrap().unwrap();
    assert_eq!(
        kept.op().map(|op| op.phase().to_owned()).as_deref(),
        Some("commit"),
        "a lease cannot read the worker's format: the op stays"
    );
    assert_eq!(last_op(home, "shop"), None);
    clean(home, "shop", Caller::before(TestUsers.related()), None).unwrap();
    let after = StoreRecord::of(home, "shop").unwrap();
    assert!(after.op().is_none(), "{:?}", after.op());
    assert_eq!(last_op(home, "shop"), None, "the worker read it current");
}

/// B6 (and B4): a worker upgrade that answered `upgraded` while another
/// holder kept the Store's lock past the bound keeps its answer; the end it
/// could not write is among its warnings, and the `op` reads ended here.
#[test]
fn an_upgrade_whose_end_is_not_written_says_so_among_its_warnings() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(temp) = TempHome::new("b6-upgraded") else {
        return;
    };
    let home = temp.path();
    if !create_local_store(home, "shop") {
        return;
    }
    let _wait = set_store_lock_wait(Duration::from_secs(1));
    let _worker = FakeWorker::on(
        home,
        Some("shop"),
        Box::new(|op: &str, stream: &mut TcpStream| {
            if op == "store.upgrade_fenced" {
                phase_frame(stream, "commit");
                let answer = SdkValue::map([
                    ("outcome", t("upgraded")),
                    ("store", t("shop")),
                    ("engine", t("sqlite")),
                    ("format_before", SdkValue::Int(2)),
                    ("format_after", SdkValue::Int(3)),
                    ("steps", SdkValue::List(Vec::new())),
                    ("warnings", SdkValue::List(Vec::new())),
                ]);
                value_frame(stream, answer);
            }
        }),
    );
    let held: RefCell<Option<EntityLock>> = RefCell::new(None);
    let outcome = {
        let mut sink = |event: SdkValue| {
            if phase_of(&event).as_deref() == Some("commit") {
                *held.borrow_mut() = Some(lock(home, "shop").unwrap());
            }
        };
        let mut events = Events::new(&mut sink);
        upgrade(home, &mut events, "shop")
    };
    let record = StoreRecord::of(home, "shop").unwrap();
    drop(held.take());
    let answer = outcome.expect("the upgrade's own answer stands");
    let warnings = format!("{:?}", answer.get("warnings"));
    assert!(
        warnings.contains("still names store.upgrade"),
        "the end not written is among the warnings: {answer:?}"
    );
    let op = record.op().expect("the record still names the upgrade");
    assert_ne!(op.standing(), Standing::Running, "it reads ended here");
}

/// B6: a worker upgrade's refusal whose end could not be written carries
/// that failure as `detail.settle`.
#[test]
fn an_upgrade_refusal_whose_end_is_not_written_carries_detail_settle() {
    unwritten_refusal("Failed");
}

/// #373/06: failure to settle a stop must reach the caller, too.
#[test]
fn a_stopped_upgrade_reports_a_store_lock_held_past_the_settlement_bound() {
    unwritten_refusal("Stopped");
}

fn unwritten_refusal(code: &'static str) {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(temp) = TempHome::new("b6-refused") else {
        return;
    };
    let home = temp.path();
    if !create_local_store(home, "shop") {
        return;
    }
    let _wait = set_store_lock_wait(Duration::from_secs(1));
    let _worker = FakeWorker::on(
        home,
        Some("shop"),
        Box::new(move |op: &str, stream: &mut TcpStream| {
            if op == "store.upgrade_fenced" {
                phase_frame(stream, "check");
                let detail =
                    SdkValue::map([("phase", t("check")), ("committed", SdkValue::Bool(false))]);
                refused_frame(stream, code, "the conversion ended", detail);
            }
        }),
    );
    let held: RefCell<Option<EntityLock>> = RefCell::new(None);
    let outcome = {
        let mut sink = |event: SdkValue| {
            if phase_of(&event).is_some() && held.borrow().is_none() {
                *held.borrow_mut() = Some(lock(home, "shop").unwrap());
            }
        };
        let mut events = Events::new(&mut sink);
        upgrade(home, &mut events, "shop")
    };
    drop(held.take());
    let refusal = outcome.expect_err("the worker refused");
    assert_eq!(refusal.code, code, "{refusal:?}");
    let record = StoreRecord::of(home, "shop").unwrap();
    let op = record.op().expect("the unwritten end cannot erase the op");
    assert_ne!(op.standing(), Standing::Running, "it reads ended here");
    assert_eq!(last_op(home, "shop"), None);
    assert!(
        refusal.message.contains("settling its entry failed too"),
        "{refusal:?}"
    );
    let settle = refusal.detail.get("settle").expect("detail.settle");
    assert_eq!(settle.get_text("code"), Some("Unavailable"), "{refusal:?}");
}

/// Local dispatch may finish while a progress callback unwinds.
#[test]
fn local_upgrade_panic_after_dispatch_keeps_format_evidence() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(temp) = TempHome::new("local-progress-panic") else {
        return;
    };
    let home = temp.path();
    if !create_local_store(home, "shop") {
        return;
    }
    let result = std::panic::catch_unwind(|| {
        let mut sink = |event: SdkValue| {
            if phase_of(&event).is_some() {
                panic!("lost progress consumer");
            }
        };
        upgrade(home, &mut Events::new(&mut sink), "shop")
    });
    assert!(result.is_err());
    let op = StoreRecord::of(home, "shop").unwrap().op().unwrap();
    assert!(op.uncertain());
    assert_eq!(op.phase(), "commit");
}

/// A lost reply before the commit event still requires format evidence.
#[test]
fn a_lost_upgrade_reply_cannot_downgrade_the_recovery_point() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(temp) = TempHome::new("lost-progress") else {
        return;
    };
    let home = temp.path();
    if !create_local_store(home, "shop") {
        return;
    }
    let _worker = FakeWorker::on(
        home,
        Some("shop"),
        Box::new(|op: &str, stream: &mut TcpStream| {
            if op == "store.upgrade_fenced" {
                phase_frame(stream, "verify");
            }
        }),
    );
    let mut sink = |_| {};
    let refusal = upgrade(home, &mut Events::new(&mut sink), "shop").unwrap_err();
    assert_eq!(refusal.code, "Unknown");
    let op = StoreRecord::of(home, "shop").unwrap().op().unwrap();
    assert!(op.uncertain());
    assert_eq!(op.phase(), "commit");
}

/// N11: an unknown outcome leaves the `op` at the phase the run reached,
/// even when the record could not follow it there.
#[test]
fn an_unknown_upgrade_is_left_at_the_phase_it_reached() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(temp) = TempHome::new("n11") else {
        return;
    };
    let home = temp.path();
    if !create_local_store(home, "shop") {
        return;
    }
    let _wait = set_store_lock_wait(Duration::from_secs(1));
    let _worker = FakeWorker::on(
        home,
        Some("shop"),
        Box::new(|op: &str, stream: &mut TcpStream| {
            if op == "store.upgrade_fenced" {
                phase_frame(stream, "verify");
                phase_frame(stream, "commit");
                // the connection closes with no answer: `Unknown`
            }
        }),
    );
    let held: RefCell<Option<EntityLock>> = RefCell::new(None);
    let outcome = {
        let mut sink = |event: SdkValue| match phase_of(&event).as_deref() {
            Some("verify") => *held.borrow_mut() = Some(lock(home, "shop").unwrap()),
            Some("commit") => drop(held.borrow_mut().take()),
            _ => {}
        };
        let mut events = Events::new(&mut sink);
        upgrade(home, &mut events, "shop")
    };
    let refusal = outcome.expect_err("a lost answer");
    assert_eq!(refusal.code, "Unknown", "{refusal:?}");
    let op = StoreRecord::of(home, "shop")
        .unwrap()
        .op()
        .expect("the unknown upgrade's op stays");
    assert_eq!(op.phase(), "commit", "the phase the run reached: {op:?}");
    assert!(op.uncertain(), "{op:?}");
}

/// N9: a stop raised while another holder keeps the Store's lock does not
/// wait out the lock's bound before the commit point.
#[test]
fn a_stop_is_not_held_up_by_a_phase_write_before_the_commit_point() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(temp) = TempHome::new("n9") else {
        return;
    };
    let home = temp.path();
    if !create_local_store(home, "shop") {
        return;
    }
    let _wait = set_store_lock_wait(Duration::from_secs(3));
    let _worker = FakeWorker::on(
        home,
        Some("shop"),
        Box::new(|op: &str, stream: &mut TcpStream| {
            if op == "store.upgrade_fenced" {
                phase_frame(stream, "convert");
                phase_frame(stream, "verify");
                let detail =
                    SdkValue::map([("phase", t("verify")), ("committed", SdkValue::Bool(false))]);
                refused_frame(stream, "Stopped", "stopped before COMMIT", detail);
            }
        }),
    );
    let flag = Arc::new(AtomicBool::new(false));
    let held: RefCell<Option<EntityLock>> = RefCell::new(None);
    let (raised, seen) = (RefCell::new(None), RefCell::new(None));
    let outcome = {
        let mut sink = |event: SdkValue| match phase_of(&event).as_deref() {
            Some("convert") => {
                *held.borrow_mut() = Some(lock(home, "shop").unwrap());
                flag.store(true, Ordering::SeqCst);
                *raised.borrow_mut() = Some(Instant::now());
            }
            Some("verify") => {
                *seen.borrow_mut() = Some(Instant::now());
                drop(held.borrow_mut().take());
            }
            _ => {}
        };
        let mut events = Events::with_stop(&mut sink, Stop::from_flag(flag.clone()));
        upgrade(home, &mut events, "shop")
    };
    drop(held.take());
    let refusal = outcome.expect_err("the run stopped");
    assert_eq!(refusal.code, "Stopped", "{refusal:?}");
    let (raised, seen) = (raised.take().unwrap(), seen.take().unwrap());
    let waited = seen.duration_since(raised);
    assert!(
        waited < Duration::from_millis(1500),
        "the verify write waited {waited:?} for a lock past a stop"
    );
}

/// A stop past the last check preserves progress and the recovery point.
#[test]
fn upgrade_progress_does_not_rewrite_the_recovery_point() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(temp) = TempHome::new("b5") else {
        return;
    };
    let home = temp.path();
    if !create_local_store(home, "shop") {
        return;
    }
    let _worker = FakeWorker::on(
        home,
        Some("shop"),
        Box::new(|op: &str, stream: &mut TcpStream| {
            if op == "store.upgrade_fenced" {
                phase_frame(stream, "verify");
                phase_frame(stream, "commit");
                let answer = SdkValue::map([
                    ("outcome", t("upgraded")),
                    ("store", t("shop")),
                    ("engine", t("sqlite")),
                    ("format_before", SdkValue::Int(4)),
                    ("format_after", SdkValue::Int(5)),
                    ("steps", SdkValue::List(vec![t("4->5")])),
                    ("warnings", SdkValue::List(Vec::new())),
                ]);
                value_frame(stream, answer);
            }
        }),
    );
    let flag = Arc::new(AtomicBool::new(false));
    let recorded = || {
        let record = StoreRecord::of(home, "shop").unwrap();
        record.op().map(|op| op.phase().to_owned())
    };
    let mut seen = Vec::new();
    let outcome = {
        let mut sink = |event: SdkValue| {
            if let Some(phase) = phase_of(&event) {
                if phase == "verify" {
                    flag.store(true, Ordering::SeqCst);
                }
                seen.push((phase, recorded()));
            }
        };
        let mut events = Events::with_stop(&mut sink, Stop::from_flag(flag.clone()));
        upgrade(home, &mut events, "shop")
    };
    let at = |phase: &str| (phase.to_owned(), Some("commit".to_owned()));
    assert!(
        seen.ends_with(&[at("verify"), at("commit")]),
        "the recovery point changed during progress: {seen:?}"
    );
    let answer = outcome.expect("a stop past the last check is not read");
    assert_eq!(answer.get_text("outcome"), Some("upgraded"), "{answer:?}");
    assert_eq!(recorded(), None, "the upgrade's op ended");
    assert_eq!(last_op(home, "shop"), None, "it never reads stopped");
}

/// B6 for a compaction's marker: a refusal carries the end it could not
/// write as `detail.settle`; a report, which has no place for it, leaves
/// it in `sweep.jsonl`.
#[test]
fn a_compaction_whose_marker_end_is_not_written_says_so() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(temp) = TempHome::new("b6-compact") else {
        return;
    };
    let home = temp.path();
    if !create_local_store(home, "shop") {
        return;
    }
    let _wait = set_store_lock_wait(Duration::from_secs(1));
    let answers = Arc::new(Mutex::new(vec!["value", "refused"]));
    let next = answers.clone();
    let _worker = FakeWorker::on(
        home,
        Some("shop"),
        Box::new(move |op: &str, stream: &mut TcpStream| {
            if op == "store.file" {
                // the settle of the first run's ended marker reads the
                // run's own record there: nothing runs
                value_frame(stream, SdkValue::map([("state", t("idle"))]));
                return;
            }
            if op != "store.compact" {
                return;
            }
            phase_frame(stream, "build");
            match next.lock().unwrap().pop() {
                Some("refused") => {
                    refused_frame(stream, "Failed", "the rebuild failed", SdkValue::Null)
                }
                _ => value_frame(stream, SdkValue::map([("residue_bytes", SdkValue::Int(0))])),
            }
        }),
    );
    let run = || {
        let held: RefCell<Option<EntityLock>> = RefCell::new(None);
        let mut sink = |event: SdkValue| {
            if phase_of(&event).as_deref() == Some("build") {
                let op = StoreRecord::of(home, "shop").unwrap().op().unwrap();
                assert_eq!(op.phase(), "mark");
                assert!(op.uncertain());
                *held.borrow_mut() = Some(lock(home, "shop").unwrap());
            }
        };
        let mut events = Events::new(&mut sink);
        let outcome = compact(home, &mut events, "shop");
        drop(held.take());
        outcome
    };
    let refusal = run().expect_err("the worker refused");
    assert_eq!(refusal.code, "Failed", "{refusal:?}");
    assert!(
        refusal.detail.get("settle").is_some(),
        "the marker's end goes beside the refusal: {refusal:?}"
    );
    // the op the refusal left in this process is settled by the next call
    let report = run().expect("the worker's report");
    assert_eq!(report.get_int("residue_bytes"), Some(0), "{report:?}");
    assert!(
        swept(home).contains("store.compact's marker"),
        "a report's marker failure goes to sweep.jsonl: {}",
        swept(home)
    );
}

/// B3: a leftover delete on another machine whose end could not be written
/// carries that failure, and the cleanup does not then read its own `op`
/// as another call's (`Busy`).
#[test]
fn a_leftover_delete_whose_end_is_not_written_is_not_read_as_another_call() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(temp) = TempHome::new("b3") else {
        return;
    };
    let home = temp.path();
    if !create_local_store(home, "shop") {
        return;
    }
    let _wait = set_store_lock_wait(Duration::from_secs(1));
    let (release, released) = std::sync::mpsc::channel::<()>();
    let released = Mutex::new(released);
    let root = home.to_path_buf();
    let _worker = FakeWorker::on(
        home,
        None,
        Box::new(move |op: &str, stream: &mut TcpStream| {
            if op != "store.file" {
                return;
            }
            // another holder keeps the Store's lock past the bound
            let held = lock(&root, "shop").unwrap();
            refused_frame(
                stream,
                "Failed",
                "the copy could not be removed",
                SdkValue::Null,
            );
            let _ = released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10));
            drop(held);
        }),
    );
    let path = paths::store_record(home, "shop");
    let record = read_record(&path).unwrap().unwrap();
    let left = SdkValue::List(vec![SdkValue::map([
        ("kind", t("partial")),
        ("on", t("box")),
        ("by", t("op-earlier-move")),
        ("at", SdkValue::Int(1)),
    ])]);
    write_record(&path, &disk::with_field(record, "leftovers", left)).unwrap();
    let cleaned = clean(home, "shop", Caller::before(TestUsers.related()), None);
    let _ = release.send(());
    cleaned.expect("its own ended op is no other call's");
    assert!(
        swept(home).contains("settling its entry failed too"),
        "the end not written is logged beside the delete's failure: {}",
        swept(home)
    );
}

/// B6 for `backup.create`: a refusal whose end could not be written
/// carries it as `detail.settle`.
#[test]
fn a_backup_whose_end_is_not_written_carries_detail_settle() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(temp) = TempHome::new("b6-backup") else {
        return;
    };
    let home = temp.path();
    if !create_local_store(home, "shop") {
        return;
    }
    let _wait = set_store_lock_wait(Duration::from_secs(1));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (release, released) = std::sync::mpsc::channel::<()>();
    let root = home.to_path_buf();
    let server = std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let mut held = None;
        let until = Instant::now() + Duration::from_secs(20);
        while Instant::now() < until {
            if released.try_recv().is_ok() {
                return;
            }
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                    let mut request = [0u8; 4096];
                    let _ = stream.read(&mut request);
                    // the first request: another holder takes the Store's lock
                    if held.is_none() {
                        held = Some(lock(&root, "shop").unwrap());
                    }
                    let _ = stream.write_all(
                        b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => return,
            }
        }
    });
    layerfs_store::backup::secret::write(home, "archive", "mock-secret-key").unwrap();
    let bucket = SdkValue::map([
        ("name", t("archive")),
        ("provider", t("minio")),
        ("endpoint", t(&endpoint)),
        ("bucket", t("bkt")),
        ("prefix", t("p")),
        ("region", t("us-east-1")),
        ("access_key", t("mock-access-key")),
    ]);
    write_entity(&paths::bucket_record(home, "archive"), &bucket).unwrap();
    let request = BackupCreate {
        store: "shop".to_owned(),
        bucket: "archive".to_owned(),
        file: None,
    };
    let mut sink = |_| {};
    let mut events = Events::new(&mut sink);
    let outcome = backup_create(home, &mut events, &request);
    let _ = release.send(());
    let _ = server.join();
    let refusal = outcome.expect_err("the bucket refused");
    assert!(
        refusal.detail.get("settle").is_some(),
        "the end not written goes beside the refusal: {refusal:?}"
    );
}

/// N4: a new Store's install whose record could not be written removes
/// the link it made; what it could not remove goes beside the refusal as
/// `detail.cleanup`.
#[test]
fn an_install_that_cannot_remove_what_it_made_says_so() {
    rollback_failure(false);
}

#[test]
fn rollback_reports_project_cleanup_failure_and_keeps_the_staging_witness() {
    rollback_failure(true);
}

fn rollback_failure(projects: bool) {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(temp) = TempHome::new("n4") else {
        return;
    };
    let home = temp.path();
    if !create_local_store(home, "shop") {
        return;
    }
    let staged = home.join("staged.sqlite");
    std::fs::copy(paths::store_file(home, "shop"), &staged).unwrap();
    let shop = StoreRecord::of(home, "shop").unwrap();
    let record = StoreRecord::from_record("dst", shop.to_record().clone());
    let gate = home.join("gate.sock");
    let listener = std::os::unix::net::UnixListener::bind(&gate).unwrap();
    let folder = paths::store_dir(home, "dst");
    let locked = folder.clone();
    let parked = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut line = [0u8; 64];
        let _ = stream.read(&mut line);
        if projects {
            std::fs::create_dir(locked.join("project")).unwrap();
        }
        // the record cannot be written, nor the link removed
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
        let _ = stream.write_all(b"g");
    });
    std::env::set_var("LAYERFS_STAGE_GATE", &gate);
    std::env::set_var("LAYERFS_STAGE_POINT", "backup.restore:AfterProjects");
    let installed = layerfs_store::backup::jobs::restore::install(
        home,
        "dst",
        "archive",
        None,
        &record,
        &staged,
        TestUsers.related(),
    );
    std::env::remove_var("LAYERFS_STAGE_GATE");
    std::env::remove_var("LAYERFS_STAGE_POINT");
    parked.join().unwrap();
    let file_left = paths::store_file(home, "dst").exists();
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
    let refusal = installed.expect_err("the record could not be written");
    assert!(file_left, "the link stayed: the test made it unremovable");
    assert!(
        refusal.message.contains("cleaning up failed too"),
        "{refusal:?}"
    );
    let cleanup = refusal.detail.get("cleanup").expect("detail.cleanup");
    let residue = if projects { "project" } else { "store.sqlite" };
    assert!(staged.is_file());
    assert!(
        cleanup
            .get_text("message")
            .is_some_and(|m| m.contains(residue)),
        "{refusal:?}"
    );
}

/// The failure beside an answer (`detail.settle` or `detail.cleanup`).
fn beside_of(refusal: &SdkRefusal) -> &SdkValue {
    (refusal.detail.get("settle"))
        .or_else(|| refusal.detail.get("cleanup"))
        .unwrap_or_else(|| panic!("no failure beside the answer: {refusal:?}"))
}

/// #373 review F1: a lock held past its bound says nothing was changed,
/// true of its own wait only. An end that could not be written for it
/// ([`intent::unended`]), and an answer that carries it or the raw lock
/// failure beside an effect that already happened ([`intent::with_settle`],
/// [`intent::beside`]), never say so: not in the message, not in the detail.
#[test]
fn an_unwritten_end_never_says_nothing_was_changed() {
    use layerfs_home::reply::outcome::refused;
    use layerfs_store::admin::record::intent;
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(temp) = TempHome::new("f1") else {
        return;
    };
    let home = temp.path();
    if !create_local_store(home, "shop") {
        return;
    }
    let _wait = set_store_lock_wait(Duration::from_secs(1));
    let op = intent::begin(home, "shop", intent::COMPACT, "mark", SdkValue::Null).unwrap();
    let held = lock(home, "shop").unwrap();
    let raw = lock(home, "shop").expect_err("another holder keeps the lock");
    let left = intent::leave(home, "shop", &op, "the answer was lost");
    drop(held);
    assert!(
        raw.message.contains("nothing was changed"),
        "the lock's own words: {raw:?}"
    );
    let failure = left.expect_err("the record could not be written");
    assert!(
        !failure.message.contains("nothing was changed"),
        "{failure:?}"
    );
    let gone = || refused("Failed", "the Store's bytes are gone");
    let answers = [
        intent::with_settle(gone(), Err(failure)),
        intent::beside(gone(), intent::Beside::Cleanup, &raw),
    ];
    for answer in answers {
        assert!(
            !answer.message.contains("nothing was changed"),
            "{answer:?}"
        );
        let beside = beside_of(&answer).get_text("message").unwrap_or_default();
        assert!(!beside.contains("nothing was changed"), "{answer:?}");
    }
}

/// #373 review F2: an end of an `op` whose Store record is gone (a
/// remove's folder delete took it, or the whole folder) says the record
/// is gone, never that it still names the `op`.
#[test]
fn an_end_whose_record_is_gone_never_says_the_record_still_names_it() {
    use layerfs_store::admin::record::intent;
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(temp) = TempHome::new("f2") else {
        return;
    };
    let home = temp.path();
    if !create_local_store(home, "shop") {
        return;
    }
    let op = intent::begin(home, "shop", intent::COMPACT, "mark", SdkValue::Null).unwrap();
    std::fs::remove_file(paths::store_record(home, "shop")).unwrap();
    let left = intent::leave(home, "shop", &op, "the answer was lost");
    let finished = intent::finish(home, "shop", &op);
    std::fs::remove_dir_all(paths::store_dir(home, "shop")).unwrap();
    let folder_gone = intent::leave(home, "shop", &op, "the answer was lost");
    for answer in [left, finished, folder_gone] {
        let answer = answer.expect_err("there is no record to write");
        assert!(!answer.message.contains("still names"), "{answer:?}");
        assert!(answer.message.contains("record is gone"), "{answer:?}");
    }
}

/// #373 review F3: a dead upgrade at its commit point whose Store's format
/// cannot be read may have committed, so it cannot be told: a lease keeps
/// the `op` and a write call refuses `Busy`, never settling it `stopped`.
/// Once the format reads again (`current`), it settles as the success.
#[test]
fn a_dead_upgrade_whose_format_cannot_be_read_keeps_its_op() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    if layerfs_home::lock::flock::euid() == 0 {
        crate::not_run::not_run("an unreadable file does not stop uid 0");
        return;
    }
    let Some(temp) = TempHome::new("f3-local") else {
        return;
    };
    let home = temp.path();
    if !create_local_store(home, "shop") {
        return;
    }
    dead_upgrade(home, "shop", "commit");
    let file = paths::store_file(home, "shop");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
    let kept = settle_dead(home, "shop");
    let cleaned = clean(home, "shop", Caller::before(TestUsers.related()), None);
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let kept = kept.unwrap().unwrap();
    assert_eq!(
        kept.op().map(|op| op.phase().to_owned()).as_deref(),
        Some("commit"),
        "a lease that cannot read the format keeps the op"
    );
    let refusal = cleaned.expect_err("a write call that cannot read the format");
    assert_eq!(refusal.code, "Busy", "{refusal:?}");
    assert_eq!(
        last_op(home, "shop"),
        None,
        "an upgrade whose format was not read never reads stopped"
    );
    let settled = settle_dead(home, "shop").unwrap().unwrap();
    assert!(settled.op().is_none(), "{:?}", settled.op());
    assert_eq!(last_op(home, "shop"), None);
}

/// F3 on a worker: a format status the worker does not send as
/// `outdated` or `unsupported` (here none it knows) cannot be told either.
#[test]
fn a_dead_worker_upgrade_whose_format_status_is_unknown_keeps_its_op() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(temp) = TempHome::new("f3-worker") else {
        return;
    };
    let home = temp.path();
    if !create_local_store(home, "shop") {
        return;
    }
    let _worker = FakeWorker::on(
        home,
        Some("shop"),
        Box::new(|op: &str, stream: &mut TcpStream| {
            if op == "store.format" {
                value_frame(
                    stream,
                    SdkValue::map([("status", t("garbled")), ("guarded", SdkValue::Bool(true))]),
                );
            }
        }),
    );
    dead_upgrade(home, "shop", "commit");
    let cleaned = clean(home, "shop", Caller::before(TestUsers.related()), None);
    let refusal = cleaned.expect_err("a status that names no format cannot be told");
    assert_eq!(refusal.code, "Busy", "{refusal:?}");
    let kept = StoreRecord::of(home, "shop").unwrap();
    assert_eq!(
        kept.op().map(|op| op.phase().to_owned()).as_deref(),
        Some("commit"),
        "{:?}",
        kept.op()
    );
    assert_eq!(last_op(home, "shop"), None, "it never reads stopped");
}
