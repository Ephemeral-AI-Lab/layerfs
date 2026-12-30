//! `store.upgrade`'s control half (#804 §2, §5.1 step 1, §11 F, H, M, N):
//! the exclusive operation it records, the refusals made before the engine
//! is reached (each one changes nothing), the adoption of an earlier
//! upgrade left unresolved, the worker's `store.upgrade` refusals and its
//! `store.cancel` plumbing, and the `format` section's shape. Nothing here
//! needs the engine's conversion (`store_upgrade_engine.rs` does).
// Exercises the Unix worker server and its Store operations.
#![cfg(unix)]
#[path = "../support/root.rs"]
mod root;
#[path = "../support/worker_store.rs"]
mod worker_store;

use layerfs_home::disk::{self, paths, write_record};
use layerfs_home::names::StoreName;
use layerfs_home::record::intent::{Op, Standing};
use layerfs_home::reply::events::Events;
use layerfs_machine::route;
use layerfs_persistence::upgrade::{Format, FormatStatus};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store::admin::record::intent;
use layerfs_store::admin::record::store::StoreRecord;
use layerfs_store::upgrade::{Running, CANCEL_OP, FORMAT_OP, WORKER_OP};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use worker_store::{placed, scratch, store_record};

fn t(text: &str) -> SdkValue {
    SdkValue::text(text)
}

/// A home with sqlite Store `shop` on native, or `None` where this
/// filesystem cannot hold a directly opened Store.
fn home_with_shop(tag: &str) -> Option<PathBuf> {
    let home = scratch(tag).join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    layerfs_home::disk::open(&home).unwrap();
    match layerfs_store::backend::sqlite::create::create(
        &home,
        &StoreName::parse("shop").unwrap(),
        None,
    ) {
        Ok(_) => Some(home),
        Err(refusal) if refusal.message.contains("does not carry SQLite locks") => {
            eprintln!("NOT RUN: this filesystem cannot hold a directly opened Store: {refusal:?}");
            None
        }
        Err(refusal) => panic!("store.create: {refusal:?}"),
    }
}

/// The Store's file, byte for byte, and whether a sidecar is beside it.
fn file_state(root: &Path) -> (Vec<u8>, bool) {
    let file = paths::store_file(root, "shop");
    let wal = PathBuf::from(format!("{}-wal", file.display()));
    (std::fs::read(&file).unwrap(), wal.exists())
}

/// `store upgrade shop` through the control call, with its events.
fn upgrade(home: &Path) -> (Result<SdkValue, SdkRefusal>, Vec<SdkValue>) {
    let mut seen = Vec::new();
    let mut sink = |event| seen.push(event);
    let name = StoreName::parse("shop").unwrap();
    let outcome = layerfs_store::admin::with_users::upgrade(
        home,
        &mut Events::new(&mut sink),
        &name,
        &layerfs_sandbox::users::STORE,
    );
    (outcome, seen)
}

fn op_of(home: &Path) -> Option<Op> {
    StoreRecord::of(home, "shop").unwrap().op()
}

/// A live process other than this one, holding nothing.
fn other_process() -> std::process::Child {
    std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap()
}

/// `upgrade` is exclusive and shows as `upgrade`.
#[test]
fn the_upgrade_operation_is_exclusive_and_shows_as_upgrade() {
    assert!(intent::exclusive(intent::UPGRADE));
    assert_eq!(intent::word(intent::UPGRADE), "upgrade");
}

/// F: another process's lease is `InUse`, naming it; nothing is written
/// and the file is unchanged.
#[test]
fn another_process_s_lease_refuses_in_use_and_changes_nothing() {
    let Some(home) = home_with_shop("lease") else {
        return;
    };
    let before = file_state(&home);
    let mut holder = other_process();
    disk::private_dir(&paths::lease_dir(&home, "shop")).unwrap();
    let lease = paths::lease_dir(&home, "shop").join(holder.id().to_string());
    std::fs::write(&lease, "1\n").unwrap();
    let (outcome, events) = upgrade(&home);
    let _ = holder.kill();
    let _ = holder.wait();
    let refusal = outcome.unwrap_err();
    assert_eq!(refusal.code, "InUse", "{refusal:?}");
    assert!(
        refusal.message.contains(&holder.id().to_string()),
        "{refusal:?}"
    );
    assert!(events.is_empty(), "{events:?}");
    assert!(op_of(&home).is_none(), "nothing is recorded");
    assert_eq!(file_state(&home), before);
}

/// F: this process's own lease (a call holding the Store) is `InUse`
/// once the operation is written, and the operation is dropped again.
#[test]
fn this_process_s_lease_refuses_in_use_and_drops_the_operation() {
    let Some(home) = home_with_shop("own") else {
        return;
    };
    let before = file_state(&home);
    let held = layerfs_store::admin::open::lease::hold(&home, "shop").unwrap();
    let (outcome, _) = upgrade(&home);
    drop(held);
    let refusal = outcome.unwrap_err();
    assert_eq!(refusal.code, "InUse", "{refusal:?}");
    assert!(op_of(&home).is_none(), "the operation is dropped");
    assert_eq!(file_state(&home), before);
}

/// F: a Sandbox running a daemon of the Store is `InUse` (the control
/// call reads the Sandbox records; records layout 4).
#[test]
fn a_sandbox_running_its_daemon_refuses_in_use() {
    let Some(home) = home_with_shop("sandbox") else {
        return;
    };
    let before = file_state(&home);
    let sandbox = SdkValue::map([
        ("v", SdkValue::Int(1)),
        ("layout", SdkValue::Int(5)),
        ("name", t("s1")),
        ("machine", t(layerfs_home::names::HOST_MACHINE)),
        (
            "daemons",
            SdkValue::List(vec![SdkValue::map([
                ("store", t("shop")),
                ("state", t("started")),
            ])]),
        ),
    ]);
    write_record(&paths::sandbox_record(&home, "s1"), &sandbox).unwrap();
    let (outcome, _) = upgrade(&home);
    let refusal = outcome.unwrap_err();
    assert_eq!(refusal.code, "InUse", "{refusal:?}");
    assert!(refusal.message.contains("s1"), "{refusal:?}");
    assert!(op_of(&home).is_none());
    assert_eq!(file_state(&home), before);
}

/// F: another operation running on the Store is `Busy`, naming it, and
/// stays the Store's operation.
#[test]
fn another_running_operation_refuses_busy() {
    let Some(home) = home_with_shop("busy") else {
        return;
    };
    let before = file_state(&home);
    let backup = intent::begin(&home, "shop", intent::BACKUP, "upload", SdkValue::Null).unwrap();
    let (outcome, _) = upgrade(&home);
    let refusal = outcome.unwrap_err();
    assert_eq!(refusal.code, "Busy", "{refusal:?}");
    assert_eq!(op_of(&home).unwrap().id(), backup.id());
    assert_eq!(file_state(&home), before);
}

/// A dead uncertain operation left by another call is settled to
/// `last_op`, and the upgrade then runs (a new Store answers `current`).
#[test]
fn another_call_s_dead_operation_settles_to_last_op_without_refusal() {
    let Some(home) = home_with_shop("dead-other") else {
        return;
    };
    let compact = intent::begin(&home, "shop", intent::COMPACT, "build", SdkValue::Null).unwrap();
    intent::leave(&home, "shop", &compact, "lost").unwrap();
    // the dead compaction is settled and the upgrade runs: the Store is new
    let (outcome, _) = upgrade(&home);
    let answer = outcome.unwrap_or_else(|refusal| panic!("{refusal:?}"));
    assert_eq!(answer.get_text("outcome"), Some("current"), "{answer:?}");
    assert!(op_of(&home).is_none());
    let rec = StoreRecord::of(&home, "shop").unwrap();
    let last = rec
        .field(layerfs_store::admin::record::store::LAST_OP)
        .expect("last_op recorded");
    assert_eq!(last.get_text("name"), Some("store.compact"));
    assert_eq!(last.get_text("phase"), Some("build"));
    assert_eq!(last.get_text("outcome"), Some("stopped"));
}

/// A dead uncertain upgrade reads `ready` (never `broken` `unresolved`),
/// does not block leases or other calls, and settles to `last_op` on the next
/// explicit recovery call.
#[test]
fn a_dead_upgrade_reads_ready_and_settles_to_last_op() {
    let Some(home) = home_with_shop("settle-upgrade") else {
        return;
    };
    let earlier = intent::begin(&home, "shop", intent::UPGRADE, "convert", SdkValue::Null).unwrap();
    intent::leave(&home, "shop", &earlier, "the worker's reply was lost").unwrap();
    let record = StoreRecord::of(&home, "shop").unwrap();
    assert_eq!(record.op().unwrap().standing(), Standing::Unresolved);
    assert!(layerfs_store::admin::status::state::held(&record).is_none());
    let held = layerfs_store::admin::open::lease::hold(&home, "shop").unwrap();
    drop(held);
    let after = StoreRecord::of(&home, "shop").unwrap();
    assert_eq!(after.to_record(), record.to_record());
    layerfs_store::admin::record::settle::settle_dead(&home, "shop").unwrap();
    let settled = StoreRecord::of(&home, "shop").unwrap();
    assert!(settled.op().is_none());
    let last = settled
        .field(layerfs_store::admin::record::store::LAST_OP)
        .expect("last_op");
    assert_eq!(last.get_text("name"), Some("store.upgrade"));
    assert_eq!(last.get_text("phase"), Some("convert"));
    assert_eq!(last.get_text("outcome"), Some("stopped"));
    // A re-run after another dead upgrade settles it and answers `current`.
    let earlier2 =
        intent::begin(&home, "shop", intent::UPGRADE, "convert", SdkValue::Null).unwrap();
    intent::leave(&home, "shop", &earlier2, "lost again").unwrap();
    let (outcome, _) = upgrade(&home);
    let answer = outcome.unwrap_or_else(|refusal| panic!("{refusal:?}"));
    assert_eq!(answer.get_text("outcome"), Some("current"), "{answer:?}");
    assert!(op_of(&home).is_none(), "settled op stays cleared");
}

/// A dead upgrade at its commit point may have committed, so the Store's
/// format decides (B4). A current Store is the upgraded one: its `op` ends
/// with no `last_op`, and a retry answers `current`. An old one never got its
/// COMMIT: `last_op` says `stopped` in `commit`, and a retry runs again, here
/// refused, as this release has no step for it. Neither changes the file.
#[test]
fn a_dead_upgrade_at_commit_settles_by_the_store_s_format_and_a_retry_runs() {
    for (user_version, committed) in [(None, true), (Some(82u32), false)] {
        let Some(home) = home_with_shop(&format!("settle-commit-{committed}")) else {
            return;
        };
        let file = paths::store_file(&home, "shop");
        layerfs_store::admin::open::close::close(&file).unwrap();
        if let Some(version) = user_version {
            let mut bytes = std::fs::read(&file).unwrap();
            bytes[60..64].copy_from_slice(&version.to_be_bytes());
            std::fs::write(&file, bytes).unwrap();
        }
        let before = file_state(&home);
        let dead = || {
            let op = intent::begin(&home, "shop", intent::UPGRADE, "commit", SdkValue::Null);
            intent::leave(&home, "shop", &op.unwrap(), "killed at the COMMIT").unwrap();
        };
        let last = || {
            let record = StoreRecord::of(&home, "shop").unwrap();
            assert!(record.op().is_none(), "{committed}: {:?}", record.op());
            let last = record.field(layerfs_store::admin::record::store::LAST_OP);
            last.map(|last| {
                let word = |key| last.get_text(key).unwrap_or_default().to_owned();
                [word("name"), word("phase"), word("outcome")]
            })
        };
        let stopped = ["store.upgrade", "commit", "stopped"].map(str::to_owned);
        // any call that takes the Store's record settles it
        dead();
        layerfs_store::admin::record::settle::settle_dead(&home, "shop").unwrap();
        assert_eq!(last(), (!committed).then(|| stopped.clone()));
        // so does the retry, which then does its own work
        dead();
        match upgrade(&home).0 {
            Ok(answer) => {
                assert!(committed, "{answer:?}");
                assert_eq!(answer.get_text("outcome"), Some("current"), "{answer:?}");
                assert_eq!(last(), None);
            }
            Err(refusal) => {
                assert!(!committed, "{refusal:?}");
                assert_eq!(refusal.code, "Unsupported", "{refusal:?}");
                assert!(op_of(&home).is_none());
            }
        }
        assert_eq!(file_state(&home), before, "{committed}: the file changed");
    }
}

/// H: the worker's `store.cancel` sets the flag of the upgrade of that id
/// running there, on a connection of its own, and an id with no running
/// upgrade is `NotFound`; the flag goes when the run ends.
#[test]
fn the_worker_s_cancel_sets_the_running_upgrade_s_flag() {
    let fixture = placed("cancel", |listener, root| {
        std::thread::spawn(move || {
            layerfs_api::worker::serve::serve(listener, worker_store::SECRET.into(), root)
        });
    });
    let running = Running::register("op-cancel-1").unwrap();
    assert!(!running.flag().load(Ordering::SeqCst));
    // one id runs once
    assert_eq!(Running::register("op-cancel-1").err().unwrap().code, "Busy");
    let args = SdkValue::map([("op", t("op-cancel-1"))]);
    let answer = route::call(&fixture.endpoint, CANCEL_OP, args.clone(), &mut |_| {}).unwrap();
    assert_eq!(answer, SdkValue::Map(Vec::new()));
    assert!(running.flag().load(Ordering::SeqCst));
    drop(running);
    let refusal = route::call(&fixture.endpoint, CANCEL_OP, args, &mut |_| {}).unwrap_err();
    assert_eq!(refusal.code, "NotFound", "{refusal:?}");
    let refusal =
        route::call(&fixture.endpoint, CANCEL_OP, SdkValue::Null, &mut |_| {}).unwrap_err();
    assert_eq!(refusal.code, "InvalidInput", "{refusal:?}");
    fixture.remove();
}

/// The worker's `store.upgrade` is refused `InUse` while another process
/// holds the Store's lease under its root, before the engine is reached,
/// and the call through the home passes that refusal on, drops its
/// operation and leaves the file as it was.
#[test]
fn the_worker_refuses_an_upgrade_of_a_store_another_process_holds() {
    let fixture = placed("worker-lease", |listener, root| {
        std::thread::spawn(move || {
            layerfs_api::worker::serve::serve(listener, worker_store::SECRET.into(), root)
        });
    });
    let before = file_state(&fixture.root);
    let mut holder = other_process();
    disk::private_dir(&paths::lease_dir(&fixture.root, "shop")).unwrap();
    let lease = paths::lease_dir(&fixture.root, "shop").join(holder.id().to_string());
    std::fs::write(&lease, "1\n").unwrap();
    use layerfs_store::backend::sqlite::step_request::{StepFrame, StoreStep};
    for step in [
        StoreStep::Snapshot,
        StoreStep::Install,
        StoreStep::Retire,
        StoreStep::PrepareRemove,
        StoreStep::Remove,
    ] {
        let frame = StepFrame::on("shop", step);
        let result = layerfs_store::backend::sqlite::step_run::run(&fixture.root, &frame);
        assert_eq!(result.unwrap_err().code, "InUse");
        assert_eq!(file_state(&fixture.root), before);
    }
    // the worker op alone
    let args = SdkValue::map([
        ("store", t("shop")),
        ("store_record", store_record(&fixture.home)),
        ("op", t("op-lease-1")),
    ]);
    // A PID-only opener predates the shared guard. Both generations of
    // caller must be refused by the current worker.
    assert_ne!(WORKER_OP, "store.upgrade");
    for op in ["store.upgrade", WORKER_OP] {
        let refusal = route::call(&fixture.endpoint, op, args.clone(), &mut |_| {}).unwrap_err();
        assert_eq!(refusal.code, "InUse", "{refusal:?}");
        assert_eq!(file_state(&fixture.root), before);
    }
    // and through the home
    let (outcome, events) = upgrade(&fixture.home);
    let _ = holder.kill();
    let _ = holder.wait();
    let refusal = outcome.unwrap_err();
    assert_eq!(refusal.code, "InUse", "{refusal:?}");
    assert!(events.is_empty(), "{events:?}");
    assert!(op_of(&fixture.home).is_none());
    assert_eq!(file_state(&fixture.root), before);
    fixture.remove();
}

/// A worker may outlive its caller. Keep the shared guard in the child,
/// then kill it without unwinding or deleting its PID file.
#[test]
fn killed_worker_releases_file_protection_without_lease_cleanup() {
    use layerfs_store::admin::open::lease::hold_worker;
    use layerfs_store::backend::sqlite::step_request::{StepFrame, StoreStep};
    use layerfs_store::backend::sqlite::step_run;
    use std::io::{BufRead, BufReader, Read};
    use std::process::{Command, Stdio};

    const ROOT: &str = "LAYERFS_TEST_GUARD_ROOT";
    if let Some(root) = std::env::var_os(ROOT) {
        let _held = hold_worker(Path::new(&root), "shop").unwrap();
        println!("GUARD_READY");
        let _ = std::io::stdin().read(&mut [0]);
        return;
    }

    for worker_first in [true, false] {
        let fixture = placed("kill-worker-guard", |_, _| {});
        let root = &fixture.root;
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "killed_worker_releases_file_protection_without_lease_cleanup",
                "--nocapture",
            ])
            .env(ROOT, root)
            .stdout(Stdio::piped())
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (send, ready) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let announced = BufReader::new(stdout)
                .lines()
                .any(|line| line.unwrap().contains("GUARD_READY"));
            let _ = send.send(announced);
        });
        assert!(ready
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap());
        let lease = paths::lease_dir(root, "shop").join(child.id().to_string());
        let snapshot = StepFrame {
            store: "shop".to_owned(),
            store_record: Some(store_record(&fixture.home)),
            step: StoreStep::Snapshot,
        }
        .placement("snapshot");
        let second = hold_worker(root, "shop").unwrap();
        drop(second);
        assert_eq!(step_run::run(root, &snapshot).unwrap_err().code, "InUse");
        let mut legacy = other_process();
        let old = paths::lease_dir(root, "shop").join(legacy.id().to_string());
        std::fs::write(&old, "1\n").unwrap();
        let before = file_state(root);
        let kill = |process: &mut std::process::Child| {
            process.kill().unwrap();
            process.wait().unwrap();
        };
        if worker_first {
            kill(&mut child);
            // Only the live PID-only holder still excludes file operations.
            assert_eq!(step_run::run(root, &snapshot).unwrap_err().code, "InUse");
            assert_eq!(file_state(root), before);
            kill(&mut legacy);
        } else {
            kill(&mut legacy);
            // The users lock alone must exclude even if the PID file is lost.
            std::fs::remove_file(&lease).unwrap();
            assert_eq!(step_run::run(root, &snapshot).unwrap_err().code, "InUse");
            assert_eq!(file_state(root), before);
            kill(&mut child);
        }
        assert_eq!(lease.is_file(), worker_first);
        assert!(old.is_file());
        step_run::run(root, &snapshot).unwrap();
        assert_eq!(lease.is_file(), worker_first);
        assert!(old.is_file());
        fixture.remove();
    }
}

#[test]
fn caller_death_during_worker_maintenance_does_not_release_the_file() {
    use layerfs_home::lock::entity;
    use layerfs_store::admin::maintenance::compact;
    use layerfs_store::backend::sqlite::step_request::{StepFrame, StoreStep};
    use layerfs_store::backend::sqlite::step_run;
    use std::io::{BufRead, BufReader, Read};
    use std::process::{Command, Stdio};
    use std::time::Duration;

    const ROLE: &str = "LAYERFS_TEST_MAINTENANCE_ROLE";
    const HOME: &str = "LAYERFS_TEST_MAINTENANCE_HOME";
    const WAIT: Duration = Duration::from_secs(15);
    if let Ok(role) = std::env::var(ROLE) {
        let home = PathBuf::from(std::env::var_os(HOME).unwrap());
        if role != "worker" {
            let _lease = layerfs_store::admin::open::lease::hold(&home, "shop").unwrap();
            println!("CALL {role}");
            let _ = std::io::stdin().read(&mut [0]);
            return;
        }
        let root = home.with_file_name("data");
        let mut pipe = std::io::stdin().lock();
        let op = pipe
            .by_ref()
            .lines()
            .find_map(|line| line.unwrap().strip_prefix("CALL ").map(str::to_owned))
            .unwrap();
        let args = SdkValue::map([
            ("store", t("shop")),
            ("store_record", store_record(&home)),
            ("op", t("op-guard")),
        ]);
        let mut progress = |_| {
            println!("IN_PROGRESS");
            // The caller's last descriptor closes only when it is killed.
            assert_eq!(pipe.read(&mut [0]).unwrap(), 0);
            println!("CALLER_GONE");
            std::thread::park_timeout(WAIT);
            Err(layerfs_home::reply::outcome::refused(
                "Unknown",
                "caller gone",
            ))
        };
        let answer = match op.as_str() {
            "upgrade" => layerfs_store::upgrade::in_worker(&root, &args, &mut progress),
            "compact" => compact::in_worker(&root, &args, &mut progress),
            _ => unreachable!(),
        };
        panic!("worker exited before kill: {answer:?}");
    }

    for op in ["upgrade", "compact"] {
        let fixture = placed(op, |_, _| {});
        let root = &fixture.root;
        let start = |role, stdin| {
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "caller_death_during_worker_maintenance_does_not_release_the_file",
                    "--nocapture",
                ])
                .env(ROLE, role)
                .env(HOME, &fixture.home)
                .stdin(stdin)
                .stdout(Stdio::piped())
                .spawn()
                .unwrap()
        };
        let mut caller = start(op, Stdio::piped());
        let mut worker = start("worker", caller.stdout.take().unwrap().into());
        let stdout = worker.stdout.take().unwrap();
        let (send, ready) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let line = line.unwrap();
                if line == "IN_PROGRESS" || line == "CALLER_GONE" {
                    send.send(line).unwrap();
                }
            }
        });
        assert_eq!(ready.recv_timeout(WAIT).unwrap(), "IN_PROGRESS");
        caller.kill().unwrap();
        caller.wait().unwrap();
        assert_eq!(ready.recv_timeout(WAIT).unwrap(), "CALLER_GONE");
        let path = root.join("store/.shop.users.lock");
        let exclusive = || entity::try_current(&path, true).unwrap();
        assert!(exclusive().is_none(), "{op}");
        let lease = paths::lease_dir(root, "shop").join(worker.id().to_string());
        std::fs::remove_file(lease).unwrap();
        let results = [StoreStep::Retire, StoreStep::Remove].map(|step| {
            let frame = StepFrame::on("shop", step);
            step_run::run(root, &frame)
        });
        worker.kill().unwrap();
        worker.wait().unwrap();
        for result in results {
            // A live compaction may refuse the step before the users lock.
            let refusal = result.unwrap_err();
            assert!(
                matches!(refusal.code.as_str(), "Busy" | "InUse"),
                "{op}: {refusal:?}"
            );
        }
        assert!(exclusive().is_some(), "{op}");
        fixture.remove();
    }
}

#[test]
fn guest_upgrade_and_live_file_steps_exclude_each_other_even_if_progress_is_lost() {
    use layerfs_home::lock::entity;
    use layerfs_store::backend::sqlite::step_request::{StepFrame, StoreStep};
    use layerfs_store::backend::sqlite::step_run;
    use std::time::Duration;

    let fixture = placed("upgrade-step", |listener, root| {
        std::thread::spawn(move || {
            layerfs_api::worker::serve::serve(listener, worker_store::SECRET.into(), root)
        });
    });
    let args = SdkValue::map([
        ("store", t("shop")),
        ("store_record", store_record(&fixture.home)),
        ("op", t("op-step")),
    ]);
    let root = &fixture.root;
    let path = paths::store_steps_lock(root, "shop");
    let before = file_state(root);
    let held = entity::take_current(&path, Duration::ZERO, "existing step").unwrap();
    let blocked = layerfs_store::upgrade::in_worker(root, &args, &mut |_| unreachable!());
    assert_eq!(blocked.unwrap_err().code, "Busy");
    let recover = SdkValue::map([("store", t("shop")), ("recover_upgrade", t("op-step"))]);
    let probe = || route::call(&fixture.endpoint, FORMAT_OP, recover.clone(), &mut |_| {});
    assert_eq!(probe().unwrap_err().code, "Busy");
    assert_eq!(file_state(root), before);
    drop(held);
    assert!(probe().unwrap().get_bool("guarded"));

    let read = StepFrame::on(
        "shop",
        StoreStep::Read {
            offset: 0,
            len: 16,
            staged: false,
        },
    );
    use layerfs_store::admin::open::lease::hold_worker;
    let first = hold_worker(root, "shop").unwrap();
    let last = first.share();
    drop(first);
    assert_eq!(step_run::run(root, &read).unwrap_err().code, "InUse");
    drop(last);
    let mut observed = false;
    let answer = layerfs_store::upgrade::in_worker(root, &args, &mut |_| {
        if !observed {
            let reconcile = SdkValue::map([
                ("store", t("shop")),
                ("machine", t("box")),
                ("incarnation", t("1")),
                ("store_record", store_record(&fixture.home)),
            ]);
            let result = route::call(&fixture.endpoint, "store.reconcile", reconcile, &mut |_| {});
            assert_eq!(result.unwrap_err().code, "InUse");
        }
        observed = true;
        assert_eq!(hold_worker(root, "shop").err().unwrap().code, "InUse");
        let _other = hold_worker(root, "other").unwrap();
        let heads = StepFrame::on("shop", StoreStep::Heads);
        assert_eq!(step_run::run(root, &heads).unwrap_err().code, "InUse");
        let probe = route::call(&fixture.endpoint, FORMAT_OP, args.clone(), &mut |_| {});
        assert_eq!(probe.unwrap_err().code, "InUse");
        assert_eq!(step_run::run(root, &read).unwrap_err().code, "Busy");
        for step in [StoreStep::Install, StoreStep::Retire, StoreStep::Remove] {
            let frame = StepFrame::on("shop", step);
            assert_eq!(step_run::run(root, &frame).unwrap_err().code, "InUse");
        }
        for step in [StoreStep::Snapshot, StoreStep::Create] {
            let frame = StepFrame::on("shop", step);
            assert_eq!(step_run::run(root, &frame).unwrap_err().code, "Busy");
        }
        Err(layerfs_home::reply::outcome::refused(
            "Unknown",
            "caller gone",
        ))
    })
    .unwrap();
    assert!(observed);
    assert_eq!(answer.get_text("outcome"), Some("current"));
    let snapshot = StepFrame {
        store: "shop".to_owned(),
        store_record: Some(store_record(&fixture.home)),
        step: StoreStep::Snapshot,
    }
    .placement("op-read");
    step_run::run(root, &snapshot).unwrap();
    step_run::run(root, &read.placement("op-read")).unwrap();
    assert_eq!(file_state(root), before);
    fixture.remove();
}

/// The worker's `store.upgrade` takes a sqlite Store's record and its op.
#[test]
fn the_worker_operation_needs_a_sqlite_record_and_an_op() {
    let fixture = placed("worker-args", |listener, root| {
        std::thread::spawn(move || {
            layerfs_api::worker::serve::serve(listener, worker_store::SECRET.into(), root)
        });
    });
    for args in [
        SdkValue::map([
            ("store", t("shop")),
            ("store_record", store_record(&fixture.home)),
        ]),
        SdkValue::map([("store", t("shop")), ("op", t("x"))]),
        SdkValue::map([
            ("store", t("shop")),
            ("op", t("x")),
            (
                "store_record",
                SdkValue::map([("name", t("shop")), ("kind", t("postgresql"))]),
            ),
        ]),
    ] {
        let refusal = route::call(&fixture.endpoint, WORKER_OP, args, &mut |_| {}).unwrap_err();
        assert_eq!(refusal.code, "InvalidInput", "{refusal:?}");
    }
    fixture.remove();
}

/// A stopped machine: the upgrade is `Unavailable` with the start as its
/// fix and records nothing; the format section says the format is not
/// known, starting nothing.
#[test]
fn a_stopped_machine_is_unavailable_and_its_format_unknown() {
    let fixture = placed("stopped", |_, _| {});
    std::fs::remove_file(paths::worker_record(&fixture.home, "box")).unwrap();
    let (outcome, _) = upgrade(&fixture.home);
    let refusal = outcome.unwrap_err();
    assert_eq!(refusal.code, "Unavailable", "{refusal:?}");
    assert_eq!(
        refusal.detail.get_text("fix"),
        Some("layerfs machine start box")
    );
    assert!(op_of(&fixture.home).is_none());
    let format = get_format(&fixture.home).unwrap();
    assert_eq!(format.get_text("status"), Some("unknown"), "{format:?}");
    assert_eq!(format.get("version"), Some(&SdkValue::Null));
    assert_eq!(format.get_int("latest"), Some(5));
    assert_eq!(format.get("fix"), Some(&SdkValue::Null));
    let items = list_formats(&fixture.home);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].get_text("status"), Some("unknown"));
    fixture.remove();
}

/// The worker's `store.format` is read-only and answers a section for a
/// Store it has (whatever the engine makes of the file) or `unknown` for
/// one it has not.
#[test]
fn the_worker_answers_a_format_section() {
    let fixture = placed("format-op", |listener, root| {
        std::thread::spawn(move || {
            layerfs_api::worker::serve::serve(listener, worker_store::SECRET.into(), root)
        });
    });
    let args = SdkValue::map([("store", t("shop"))]);
    let section = route::call(&fixture.endpoint, FORMAT_OP, args, &mut |_| {}).unwrap();
    assert!(section.get_text("status").is_some(), "{section:?}");
    assert_eq!(section.get_int("latest"), Some(5));
    let args = SdkValue::map([("store", t("other"))]);
    let section = route::call(&fixture.endpoint, FORMAT_OP, args, &mut |_| {}).unwrap();
    assert_eq!(section.get_text("status"), Some("unknown"));
    fixture.remove();
}

/// Plain `store get` and `store list` carry no `format`; `--with format`
/// adds it to the get and to every list item.
#[test]
fn only_with_format_adds_the_section() {
    let Some(home) = home_with_shop("plain") else {
        return;
    };
    let plain = get(&home, false).unwrap();
    assert!(plain.get("format").is_none(), "{plain:?}");
    let listed = layerfs_store::admin::status::list::list(
        &home,
        None,
        false,
        layerfs_sandbox::users::reads(),
    )
    .unwrap();
    let SdkValue::List(items) = listed.get("items").unwrap() else {
        panic!("{listed:?}");
    };
    assert!(items.iter().all(|item| item.get("format").is_none()));
    let format = get_format(&home).unwrap();
    for key in ["version", "latest", "status", "fix"] {
        assert!(format.get(key).is_some(), "{key}: {format:?}");
    }
    assert_eq!(list_formats(&home).len(), 1);
}

/// M (shape): each status with its fix; `latest` beside the version.
#[test]
fn the_format_section_names_each_status_and_its_fix() {
    let format = |version, status| Format {
        version,
        latest: 3,
        status,
    };
    let section = layerfs_store::admin::status::formats::section;
    let current = section(&format(Some(3), FormatStatus::Current), "shop", false);
    assert_eq!(
        current,
        SdkValue::map([
            ("version", SdkValue::Int(3)),
            ("latest", SdkValue::Int(3)),
            ("status", t("current")),
            ("fix", SdkValue::Null),
        ])
    );
    let outdated = section(&format(Some(2), FormatStatus::Outdated), "my shop", false);
    assert_eq!(outdated.get_text("status"), Some("outdated"));
    assert_eq!(
        outdated.get_text("fix"),
        Some("layerfs store upgrade 'my shop'")
    );
    let unsupported = section(&format(Some(1), FormatStatus::Unsupported), "shop", false);
    // no fix: `store remove` would delete a file another version reads (#1706)
    assert_eq!(unsupported.get("fix"), Some(&SdkValue::Null));
    let unsupported = section(&format(None, FormatStatus::Unsupported), "pg", true);
    assert_eq!(unsupported.get("version"), Some(&SdkValue::Null));
    assert_eq!(
        unsupported.get_text("fix"),
        Some("layerfs store disconnect pg")
    );
    let newer = section(&format(Some(4), FormatStatus::Newer), "shop", false);
    assert_eq!(newer.get_text("status"), Some("newer"));
    assert_eq!(newer.get("fix"), Some(&SdkValue::Null));
}

/// A stop is the public `Stopped` code with its own message.
#[test]
fn a_stop_is_public_stopped() {
    assert_eq!(
        layerfs_home::reply::outcome::public_code("Stopped"),
        "Stopped"
    );
    assert_eq!(
        layerfs_store::upgrade::STOPPED,
        "stopped before COMMIT; nothing changed"
    );
}

fn get(home: &Path, format: bool) -> Result<SdkValue, SdkRefusal> {
    let mut sink = |_| {};
    let with = layerfs_store::admin::status::get::With {
        live: false,
        stats: false,
        format,
    };
    layerfs_store::admin::status::get::get(
        home,
        &mut Events::new(&mut sink),
        "shop",
        with,
        layerfs_sandbox::users::reads(),
    )
}

/// `store get shop --with format`'s section.
fn get_format(home: &Path) -> Option<SdkValue> {
    get(home, true).unwrap().get("format").cloned()
}

/// Each `store list --with format` item's section.
fn list_formats(home: &Path) -> Vec<SdkValue> {
    let listed = layerfs_store::admin::status::list::list_with(
        home,
        None,
        false,
        true,
        layerfs_sandbox::users::reads(),
    )
    .unwrap();
    let Some(SdkValue::List(items)) = listed.get("items") else {
        panic!("{listed:?}");
    };
    items
        .iter()
        .map(|item| item.get("format").cloned().expect("a format section"))
        .collect()
}

/// A home with PostgreSQL Store `shop` recorded at `url` (nothing dialled).
fn home_with_pg(tag: &str, url: &str) -> PathBuf {
    let home = scratch(tag).join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    layerfs_home::disk::open(&home).unwrap();
    layerfs_store::backend::postgresql::login::save(&home, "shop", "unused").unwrap();
    StoreRecord::connected("shop", url, "postgres", "layerfs", "off")
        .write(&home)
        .unwrap();
    home
}

/// F (PostgreSQL): the PostgreSQL family's op writer refuses as the
/// sqlite one does, before anything is dialled: another process's lease
/// and this process's own are `InUse`, another operation `Busy`; nothing
/// is left recorded.
#[test]
fn a_postgresql_store_s_upgrade_is_refused_before_anything_is_dialled() {
    // a port nothing listens on: any dial would fail, not refuse InUse
    let home = home_with_pg("pg-refusals", "postgresql://127.0.0.1:9/postgres");
    let mut holder = other_process();
    disk::private_dir(&paths::lease_dir(&home, "shop")).unwrap();
    let lease = paths::lease_dir(&home, "shop").join(holder.id().to_string());
    std::fs::write(&lease, "1\n").unwrap();
    let (outcome, _) = upgrade(&home);
    let _ = holder.kill();
    let _ = holder.wait();
    assert_eq!(outcome.unwrap_err().code, "InUse");
    assert!(op_of(&home).is_none());
    let _ = std::fs::remove_file(&lease);

    let held = layerfs_store::admin::open::lease::hold(&home, "shop").unwrap();
    let (outcome, _) = upgrade(&home);
    drop(held);
    assert_eq!(outcome.unwrap_err().code, "InUse");
    assert!(op_of(&home).is_none());

    let backup = intent::begin(&home, "shop", intent::BACKUP, "upload", SdkValue::Null).unwrap();
    let (outcome, _) = upgrade(&home);
    assert_eq!(outcome.unwrap_err().code, "Busy");
    assert_eq!(op_of(&home).unwrap().id(), backup.id());
    intent::clear(&home, "shop", &backup).unwrap();

    // past the refusals the run reaches the server, which does not answer;
    // whatever it answers, a known outcome leaves no operation and a lost
    // one leaves it unresolved
    let (outcome, _) = upgrade(&home);
    match outcome {
        Err(refusal) if refusal.code == "Unknown" => {
            assert_eq!(op_of(&home).unwrap().standing(), Standing::Unresolved)
        }
        _ => assert!(op_of(&home).is_none()),
    }
    // the format of a server that does not answer is not known
    let format = get_format(&home).unwrap();
    assert_eq!(format.get_text("status"), Some("unknown"), "{format:?}");
    assert_eq!(format.get_int("latest"), Some(8));
}

/// A compaction record beside the Store's path under the home does not
/// refuse an upgrade routed to the Store's machine: the live file is
/// under the worker's root, which the worker checks itself.
#[test]
fn a_compaction_record_under_the_home_does_not_refuse_a_worker_upgrade() {
    let fixture = placed("worker-compact-op", |listener, root| {
        std::thread::spawn(move || {
            layerfs_api::worker::serve::serve(listener, worker_store::SECRET.into(), root)
        });
    });
    let file = paths::store_file(&fixture.home, "shop");
    let record = format!(
        "version=1\nop_id={}\ngeneration=1\nphase=build\nstarted_ms=1\nowner_pid={}\n\
         owner_pid_start=\nowner_pid_boot=\ncatalog_id=00\nnext_history_serial=1\n\
         next_pack_id=1\nnext_ordinal=1\nmark_totals=0,0,0,0\nmark_stamp=0\nhistory_rows=0\n\
         live_heads_digest={}\n",
        "00".repeat(16),
        std::process::id(),
        "00".repeat(32)
    );
    std::fs::write(format!("{}.compact-op", file.display()), record).unwrap();
    // the record reads as a compaction live on this machine
    let busy = layerfs_store::admin::maintenance::compact::refuse_while_running(&file, "shop")
        .unwrap_err();
    assert_eq!(busy.code, "Busy", "{busy:?}");
    let (outcome, _) = upgrade(&fixture.home);
    if let Err(refusal) = &outcome {
        assert!(!refusal.message.contains("being compacted"), "{refusal:?}");
    }
    assert!(op_of(&fixture.home).is_none());
    fixture.remove();
}
