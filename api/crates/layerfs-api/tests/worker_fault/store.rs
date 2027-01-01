//! A panic and a stalled caller on a worker that holds a real Store
//! (layerfs-project#177): the Store and the Sandbox tables answer the next
//! call, and a stalled `project.export` gives up the Store's lease. And a
//! `project.init` whose answer is lost names its folder copy in the home's
//! uncertain log, and the `project delete` that settles that Init removes
//! the copy (spec v20). Empty without the `worker-fault` cargo feature:
//!
//! `cargo test -p layerfs-api --features worker-fault --test worker_fault`
#![cfg(feature = "worker-fault")]
use layerfs_api::worker::fault::{Faults, OpFault};
use layerfs_home::disk::paths;
use layerfs_home::names::StoreName;
use layerfs_machine::route;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::backend::sqlite::step_request::{StepFrame, StoreStep};
use layerfs_store::data::project::frame::ExportFrame;
use std::io::Read;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::worker_store;
use worker_store::{placed, sent, until, Placed, SECRET};

fn with(tag: &str, faults: Faults) -> (Placed, Arc<Faults>) {
    let faults = Arc::new(faults);
    let serving = faults.clone();
    let placed = placed(tag, |listener, root| {
        std::thread::spawn(move || {
            layerfs_api::worker::serve::serve_with(listener, SECRET.to_owned(), root, serving)
        });
    });
    (placed, faults)
}

#[test]
fn after_a_panic_in_a_store_call_the_next_calls_work() {
    let (placed, faults) = with("panic", Faults::default());
    let folder = worker_store::folder(&placed.scratch, 4096);
    worker_store::init(&placed.home, "web", &folder).0.unwrap();
    let before = worker_store::stats(&placed.home).unwrap();
    // a Workspace status of a Sandbox that is not there: the worker settles
    // its records and its Sandbox table refuses it
    let sandbox = worker_store::sandbox_call(&placed.endpoint).unwrap_err();
    assert_eq!(sandbox.code, "NoSuchSandbox", "{sandbox:?}");
    assert!(paths::project_record(&placed.root, "shop", "api").is_file());

    faults.on("store.call", OpFault::Panic);
    let lost = worker_store::stats(&placed.home).unwrap_err();
    assert_eq!(lost.code, "Unknown", "{lost:?}");
    assert!(lost.message.contains("may have run"), "{lost:?}");
    let lines = faults.lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].starts_with("store.call panicked: "), "{lines:?}");

    // the next Store call, and a Sandbox operation, answer as before
    let after = worker_store::stats(&placed.home).unwrap();
    assert_eq!(after.get_text("store"), before.get_text("store"));
    let again = worker_store::sandbox_call(&placed.endpoint).unwrap_err();
    assert_eq!((again.code, again.message), (sandbox.code, sandbox.message));
    let folder = worker_store::folder(&placed.scratch.join("more"), 4096);
    worker_store::init(&placed.home, "more", &folder).0.unwrap();
    placed.remove();
}

/// How many event frames `stream` carries, and the frame after them (the
/// answer) when the stream is not cut first.
fn frames(mut stream: std::net::TcpStream) -> (usize, Option<SdkValue>) {
    let mut events = 0;
    loop {
        match route::read_frame(&mut stream) {
            Ok(Some(frame)) if frame.get("event").is_some() => events += 1,
            Ok(last) => return (events, last),
            Err(_) => return (events, None),
        }
    }
}

#[test]
fn a_stalled_export_ends_and_gives_up_the_store() {
    let wait = Duration::from_millis(1500);
    let (placed, faults) = with("export", Faults::default().write_wait(wait));
    // more than a socket holds: the export's parts cannot all be written
    let folder = worker_store::folder(&placed.scratch, 24 << 20);
    worker_store::init(&placed.home, "web", &folder).0.unwrap();
    let export = || {
        ExportFrame {
            store: StoreName::parse("shop").unwrap(),
            project: "web".to_owned(),
            branch: None,
            at: None,
            path: None,
            build: None,
            store_record: Some(worker_store::store_record(&placed.home)),
        }
        .encode()
    };
    let lease = paths::lease_dir(&placed.root, "shop").join(std::process::id().to_string());
    until(Duration::from_secs(5), "the Init's connections", || {
        faults.serving_now() == 0
    });

    let started = Instant::now();
    let mut stalled = sent(&placed.endpoint, "project.export", export());
    // the export is under way: its first frame is here, and it holds the lease
    let mut first = [0u8; 4];
    stalled.read_exact(&mut first).unwrap();
    assert!(lease.is_file(), "the export holds the Store's lease");
    until(wait * 6, "the stalled export's thread", || {
        faults.serving_now() == 0
    });
    assert!(started.elapsed() >= wait);
    // the lease went with it, and a push's first step on this machine runs
    assert!(!lease.exists(), "the lease outlived the export");
    assert!(!layerfs_store::admin::open::lease::held_here(
        &placed.root,
        "shop"
    ));
    let snapshot = StepFrame {
        store: "shop".to_owned(),
        store_record: Some(worker_store::store_record(&placed.home)),
        step: StoreStep::Snapshot,
    };
    let taken = route::call(
        &placed.endpoint,
        "store.file",
        snapshot.placement("snapshot").encode(),
        &mut |_| {},
    );
    let taken = taken.unwrap_or_else(|refusal| panic!("store.file snapshot: {refusal:?}"));
    assert!(
        taken.get_int("bytes").is_some_and(|bytes| bytes > 0),
        "{taken:?}"
    );
    assert!(taken.get_text("sha256").is_some(), "{taken:?}");
    drop(stalled);

    // a caller that reads gets the whole export under the same wait
    let (count, last) = frames(sent(&placed.endpoint, "project.export", export()));
    let value = last.as_ref().and_then(|frame| frame.get("value"));
    let value = value.unwrap_or_else(|| panic!("no answer after {count} frames: {last:?}"));
    assert_eq!(value.get_int("bytes"), Some((24 << 20) + 14), "{value:?}");
    assert!(count >= 3, "a prepare event and the parts: {count}");
    placed.remove();
}

/// The phase callback may unwind before the sender has run. A stop
/// raised there must survive, but a later use of the same flag must not.
#[test]
fn worker_cancel_ends_at_return_even_when_the_sink_panics() {
    use layerfs_home::reply::events::{Events, Stop};
    use std::sync::atomic::{AtomicBool, Ordering};
    for early in [true, false] {
        let tag = if early {
            "cancel-unwind"
        } else {
            "cancel-late"
        };
        let (placed, faults) = with(tag, Faults::default());
        faults.on("store.cancel", OpFault::Panic);
        let stop = Arc::new(AtomicBool::new(false));
        let mut phase = false;
        let call = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut sink = |event: SdkValue| {
                if event
                    .get("progress")
                    .and_then(|p| p.get_text("phase"))
                    .is_some()
                {
                    phase = true;
                    if early {
                        stop.store(true, Ordering::SeqCst);
                        panic!("stop during worker upgrade");
                    }
                }
            };
            layerfs_store::upgrade::upgrade_with(
                &placed.home,
                &mut Events::with_stop(&mut sink, Stop::from_flag(stop.clone())),
                "shop",
                layerfs_store::StoreUsers::related(&layerfs_sandbox::users::STORE),
            )
        }));
        assert!(phase);
        if early {
            assert!(call.is_err());
        } else {
            call.unwrap().unwrap();
            stop.store(true, Ordering::SeqCst);
        }
        until(
            Duration::from_secs(5),
            "the sender released the flag",
            || Arc::strong_count(&stop) == 1,
        );
        // A cancellation consumes the one-shot fault and is logged.
        let cancelled = faults
            .lines()
            .iter()
            .any(|l| l.starts_with("store.cancel panicked:"));
        assert_eq!(cancelled, early);
        placed.remove();
    }
}

/// C1: a worker compaction stopped once its first phase came back sends
/// one `store.cancel`; a worker that never answers it holds nothing of the
/// call. The run the cancel never reached finishes, and the call answers
/// what the worker gave, long before the cancel would be answered, with no
/// `op` left on the Store's record.
#[test]
fn a_stopped_compaction_answers_though_its_cancel_is_never_answered() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (placed, faults) = with("compact-cancel", Faults::default());
    let folder = worker_store::folder(&placed.scratch, 4096);
    worker_store::init(&placed.home, "web", &folder).0.unwrap();
    until(Duration::from_secs(5), "the Init's connections", || {
        faults.serving_now() == 0
    });
    // the cancel would run only after far longer than the call may take
    faults.on("store.cancel", OpFault::Hang(Duration::from_secs(90)));
    let (answer, answered) = std::sync::mpsc::channel();
    let (home, seen) = (placed.home.clone(), faults.clone());
    let started = Instant::now();
    std::thread::spawn(move || {
        layerfs_home::disk::open(&home).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let raised = stop.clone();
        let mut sink = |event: SdkValue| {
            let phase = event.get("progress").and_then(|p| p.get_text("phase"));
            if phase.is_some() && !raised.swap(true, Ordering::SeqCst) {
                // the stop, then its cancel standing in the worker, before
                // the run's answer is read
                until(Duration::from_secs(5), "the cancel's connection", || {
                    seen.serving_now() >= 2
                });
            }
        };
        let mut events = layerfs_home::reply::events::Events::with_stop(
            &mut sink,
            layerfs_home::reply::events::Stop::from_flag(stop),
        );
        let outcome =
            layerfs_store::admin::maintenance::compact::compact(&home, &mut events, "shop");
        let _ = answer.send(outcome);
    });
    let bound = Duration::from_secs(30);
    let outcome = match answered.recv_timeout(bound) {
        Ok(outcome) => outcome,
        Err(why) => panic!("store.compact did not answer within {bound:?}: {why:?}"),
    };
    let report = outcome.expect("the run the cancel never reached");
    assert!(report.get_text("outcome").is_some(), "{report:?}");
    assert!(started.elapsed() < bound, "{:?}", started.elapsed());
    let record = layerfs_home::disk::read_record(&paths::store_record(&placed.home, "shop"))
        .unwrap()
        .expect("Store shop's record");
    assert!(record.get("op").is_none(), "{record:?}");
    placed.remove();
}

#[test]
fn a_lost_init_names_its_copy_and_its_delete_removes_it() {
    let (placed, faults) = with("lostinit", Faults::default());
    let folder = worker_store::folder(&placed.scratch, 4096);
    // the copy is staged, then the worker's Init dies before it answers
    faults.on("project.init", OpFault::Panic);
    let before = layerfs_home::disk::now_ms();
    let lost = worker_store::init(&placed.home, "web", &folder)
        .0
        .unwrap_err();
    assert_eq!(lost.code, "Unknown", "{lost:?}");

    // one line of the uncertain log names the machine, the copy and the
    // deadline: when the request went out plus the Init's timeout
    let log = paths::log_dir(&placed.home).join("uncertain.jsonl");
    let text = std::fs::read_to_string(&log).unwrap();
    let lines: Vec<SdkValue> = (text.lines())
        .map(|line| layerfs_home::json::parse(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 1, "{text}");
    let line = &lines[0];
    assert_eq!(line.get_text("call"), Some("project.init"));
    assert_eq!(line.get_text("store"), Some("shop"));
    assert_eq!(line.get_text("project"), Some("web"));
    assert_eq!(line.get_text("machine"), Some("box"));
    assert_eq!(line.get_text("phase"), Some("install"));
    let copy = line.get_text("copy").unwrap();
    assert!(lost.message.contains(&format!("init-{copy}")), "{lost:?}");
    let deadline = line.get_int("deadline").unwrap();
    assert!(deadline > before, "{line:?}");
    let staged = placed.root.join("incoming").join(format!("init-{copy}"));
    assert!(staged.join("README.md").is_file(), "the copy is there");

    // the project is `broken` `unresolved` until `project delete` settles
    // its Init, and settling it removes the copy (spec v20), logged in the
    // home's `log/sweep.jsonl`; the uncertain line stays as a record
    let project = layerfs_home::names::ProjectRef::parse("shop/web").unwrap();
    let mut sink = |_| {};
    let deleted = layerfs_store::data::project::with_users::delete(
        &placed.home,
        &mut layerfs_home::reply::events::Events::new(&mut sink),
        &project,
        &layerfs_sandbox::users::STORE,
    )
    .unwrap_or_else(|refusal| panic!("project delete: {refusal:?}"));
    assert_eq!(deleted.get_text("outcome"), Some("deleted"), "{deleted:?}");
    assert!(!staged.exists(), "the settled Init's copy is removed");
    let swept = std::fs::read_to_string(paths::log_dir(&placed.home).join("sweep.jsonl")).unwrap();
    assert!(swept.contains(&format!("init-{copy}")), "{swept}");
    assert_eq!(swept.matches("\"init_copy\"").count(), 1, "{swept}");
    assert_eq!(std::fs::read_to_string(&log).unwrap(), text);
    placed.remove();
}

#[test]
fn a_send_unknown_records_init_staged_and_compact_cleans_it() {
    compact_after_an_unknown_send("sendunknown", true);
}

#[test]
fn a_copy_that_never_arrived_is_not_logged_as_removed() {
    compact_after_an_unknown_send("sendnothing", false);
}

/// `arrived`: a part of the copy did reach the machine.
fn compact_after_an_unknown_send(tag: &str, arrived: bool) {
    let (placed, faults) = with(tag, Faults::default());
    let folder = worker_store::folder(&placed.scratch, 4096);
    // Drop reply during staging (`project.stage`) so `init` hits `Unknown` in phase `"send"`.
    faults.on("project.stage", OpFault::Panic);
    let lost = worker_store::init(&placed.home, "web", &folder)
        .0
        .unwrap_err();
    assert_eq!(lost.code, "Unknown", "{lost:?}");

    // Home entry was abandoned, while Store leftovers keep the `init_staged` entry.
    assert!(
        !paths::project_dir(&placed.home, "shop", "web").exists(),
        "send Unknown should abandon caller project entry"
    );
    let sr = layerfs_store::admin::record::store::StoreRecord::of(&placed.home, "shop").unwrap();
    let visible = layerfs_store::admin::record::settle::visible(&sr);
    assert!(
        visible.iter().any(|l| {
            l.kind == "init_staged" && l.project.as_deref() == Some("web") && l.copy.is_some()
        }),
        "expected init_staged leftover in StoreRecord: {visible:?}"
    );
    let staged = visible.iter().find(|l| l.kind == "init_staged").unwrap();
    let id = staged.by.as_deref().unwrap().strip_prefix("op-").unwrap();
    assert_eq!(staged.copy.as_deref(), Some(id));
    assert!(!paths::project_dir(&placed.root, "shop", "web").exists());

    let copy = placed.root.join("incoming").join(format!("init-{id}"));
    if arrived {
        std::fs::create_dir_all(&copy).unwrap();
        std::fs::write(copy.join("README.md"), "on the caller\n").unwrap();
    }

    // `OpFault::Panic` was consumed by the failed `project.stage`; `store.compact` cleans it up.
    let mut sink = |_| {};
    layerfs_api::call(
        Some(crate::root::root_of(&placed.home)),
        "store.compact",
        SdkValue::map([("store", SdkValue::text("shop"))]),
        &mut sink,
    )
    .unwrap();
    let sr_after =
        layerfs_store::admin::record::store::StoreRecord::of(&placed.home, "shop").unwrap();
    assert!(
        layerfs_store::admin::record::settle::leftovers(&sr_after).is_empty(),
        "store.compact should clear init_staged leftovers"
    );
    assert!(!copy.exists(), "store.compact removes the copy");
    let swept = std::fs::read_to_string(paths::log_dir(&placed.home).join("sweep.jsonl"));
    let swept = swept.unwrap_or_default();
    assert_eq!(swept.contains(&format!("init-{id}")), arrived, "{swept}");
    let lines = swept.matches("\"init_copy\"").count();
    assert_eq!(lines, usize::from(arrived), "{swept}");
    placed.remove();
}

#[test]
fn a_move_install_lost_reply_returns_unknown_and_settles_without_resending() {
    let scratch = worker_store::scratch("move-lost-reply");
    let home = scratch.join("home");
    let root = scratch.join("data");
    std::fs::create_dir_all(&home).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    layerfs_home::disk::open(&home).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let faults = Arc::new(Faults::default());
    let serving = faults.clone();
    let guest = root.clone();
    std::thread::spawn(move || {
        layerfs_api::worker::serve::serve_with(listener, SECRET.to_owned(), guest, serving)
    });
    layerfs_home::disk::write_record(
        &paths::machine_record(&home, "box"),
        &SdkValue::map([
            ("name", SdkValue::text("box")),
            ("platform", SdkValue::text("lima")),
            ("vm_name", SdkValue::text("layerfs-00000000-box")),
        ]),
    )
    .unwrap();
    layerfs_home::disk::write_record(
        &paths::worker_record(&home, "box"),
        &SdkValue::map([
            ("address", SdkValue::text(address.to_string())),
            ("secret", SdkValue::text(SECRET)),
        ]),
    )
    .unwrap();

    let call = |name: &str, args: SdkValue| {
        layerfs_api::call(Some(crate::root::root_of(&home)), name, args, &mut |_| {})
    };
    call(
        "store.create",
        SdkValue::map([("name", SdkValue::text("shop"))]),
    )
    .unwrap();
    let folder = worker_store::folder(&scratch, 4096);
    call(
        "project.init",
        SdkValue::map([
            ("project", SdkValue::text("shop/api")),
            ("folder", SdkValue::text(folder.display().to_string())),
        ]),
    )
    .unwrap();

    faults.on("store.file:install-copy", OpFault::DropReply);
    let lost = call(
        "store.move",
        SdkValue::map([
            ("store", SdkValue::text("shop")),
            ("machine", SdkValue::text("box")),
        ]),
    )
    .unwrap_err();
    assert_eq!(lost.code, "Unknown", "{lost:?}");
    assert!(
        paths::store_file(&root, "shop").is_file(),
        "install ran on worker before reply was dropped"
    );

    let record = || layerfs_store::admin::record::store::StoreRecord::of(&home, "shop").unwrap();
    let pending = record().op().unwrap();
    // I1: Store is not blocked (`ready`, project.list and file.read work immediately).
    let status = call(
        "store.get",
        SdkValue::map([
            ("store", SdkValue::text("shop")),
            ("detail", SdkValue::Bool(true)),
        ]),
    )
    .unwrap();
    assert_eq!(status.get_text("state"), Some("ready"), "I1: {status:?}");
    let listed = call(
        "project.list",
        SdkValue::map([("store", SdkValue::text("shop"))]),
    )
    .unwrap_or_else(|e| panic!("I1 project.list blocked after lost reply: {e:?}"));
    assert!(listed.get("items").is_some(), "{listed:?}");
    let read = call(
        "file.read",
        SdkValue::map([
            ("project", SdkValue::text("shop/api")),
            ("branch", SdkValue::text("main")),
            ("path", SdkValue::text("/README.md")),
        ]),
    )
    .unwrap_or_else(|e| panic!("I1 file.read blocked after lost reply: {e:?}"));
    assert_eq!(read.get_text("text"), Some("on the caller\n"));

    assert_eq!(record().op().unwrap().id(), pending.id());
    layerfs_store::admin::record::settle::settle_dead(&home, "shop").unwrap();
    // I2/I3: settled into last_op, machine stays host, leftover copy recorded on box.
    let after_settle = call(
        "store.get",
        SdkValue::map([
            ("store", SdkValue::text("shop")),
            ("detail", SdkValue::Bool(true)),
        ]),
    )
    .unwrap();
    assert_eq!(
        after_settle.get_text("machine"),
        Some(layerfs_home::names::HOST_MACHINE)
    );
    let last_op = after_settle.get("last_op").expect("I3 last_op");
    assert_eq!(last_op.get_text("name"), Some("store.move"));
    assert_eq!(last_op.get_text("phase"), Some("install"));
    assert_eq!(last_op.get_text("outcome"), Some("stopped"));

    // I5/I6: next maintenance call (`store.compact`) cleans leftover copy on `box` without redoing move.
    call(
        "store.compact",
        SdkValue::map([("store", SdkValue::text("shop"))]),
    )
    .unwrap();
    assert!(
        !paths::store_file(&root, "shop").exists(),
        "I5: leftover copy on box must be cleaned"
    );
    let clean = call(
        "store.get",
        SdkValue::map([
            ("store", SdkValue::text("shop")),
            ("detail", SdkValue::Bool(true)),
        ]),
    )
    .unwrap();
    assert!(
        matches!(clean.get("leftovers"), Some(SdkValue::List(v)) if v.is_empty()),
        "I5 leftovers: {clean:?}"
    );
    assert!(
        matches!(
            clean.get("leftover_bytes"),
            None | Some(SdkValue::Null) | Some(SdkValue::Int(0))
        ),
        "I5 leftover_bytes: {clean:?}"
    );
    let _ = std::fs::remove_dir_all(&scratch);
}
