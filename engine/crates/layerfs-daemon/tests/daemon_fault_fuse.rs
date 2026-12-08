//! Linux `/dev/fuse` injected-panic recovery tests (`#214`), and for a kernel
//! route that panicked, still serves a request, or ended from outside (`#215`),
//! compiled when `daemon-fault` is enabled and run in the mount suite.
#![cfg(feature = "daemon-fault")]
#![cfg(target_os = "linux")]

#[path = "support/kernel/fusectl.rs"]
#[allow(dead_code)]
mod fusectl;
#[path = "../../layerfs-store-service/tests/support/installed_store.rs"]
#[allow(dead_code)]
mod installed;
#[path = "support/mounted.rs"]
#[allow(dead_code)]
mod mounted;
#[path = "support/request_retained.rs"]
#[allow(dead_code)]
mod request_retained;

use layerfs_daemon::workspace::fault::{arm, arm_pause, FaultPoint, PauseSite};
use layerfs_daemon::workspace::Failure;
use layerfs_protocol::daemon::{
    Activity, CommitControl, CommitKnowledge, ControlCode, DetachDisposition, MountPhase, Reply,
    Request, TeardownStage, UnmountControl,
};
use nix::errno::Errno;
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

static TEST_SERIAL: Mutex<()> = Mutex::new(());

#[test]
fn mounted_fuse_commit_publish_panic_allows_force_unmount_and_removes_overlay() {
    assert!(
        Path::new("/dev/fuse").exists(),
        "Linux mount suite requires /dev/fuse"
    );
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR"));
    let fixture = installed::Fixture::new(1, "daemon-fault-fuse-pub");
    let store = layerfs_daemon::bootstrap::open_store(
        fixture.config.clone(),
        installed::BINDING,
        installed::CURSOR,
        4,
        2 * 1024 * 1024,
        layerfs_storage::ReservationBlocks::default(),
    )
    .unwrap();
    let harness = mounted::Harness::new(store, &fixture.directory, fixture.branch);
    let token = harness.bind(10);
    let overlay = fixture
        .directory
        .join(format!("{}.sqlite", token.namespace));
    // the abort control binds at Attach only with fusectl mounted
    fusectl::mount();
    let _ready = harness.attach(token);

    let outcome = {
        let _guard = arm(FaultPoint::CommitPublish);
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            harness
                .service
                .execute_control(&Request::Commit(CommitControl {
                    author: None,
                    token,
                    force: false,
                    message: None,
                    expected: None,
                }))
        }))
    };
    assert!(
        outcome.is_err(),
        "expected injected panic in mounted CommitPublish"
    );

    let status = harness
        .service
        .execute_control(&Request::Status(token))
        .unwrap();
    let Reply::Status(state) = status.reply else {
        panic!("unexpected status reply: {:?}", status.reply);
    };
    assert_eq!(state.activity, Activity::Uncertain);
    assert!(state.published.is_none());

    let refused = harness
        .service
        .execute_control(&Request::ForceUnmount {
            token,
            relinquish_unknown: false,
        })
        .expect_err("mounted Uncertain requires relinquish_unknown");
    assert!(
        matches!(&refused, layerfs_daemon::workspace::Failure::Kernel(k) if k.code == ControlCode::Unknown)
    );

    let forced = harness
        .service
        .execute_control(&Request::ForceUnmount {
            token,
            relinquish_unknown: true,
        })
        .expect("mounted ForceUnmount with relinquish_unknown must succeed after Commit panic");
    let Reply::ForceUnmounted(done) = forced.reply else {
        panic!("unexpected force reply: {:?}", forced.reply);
    };
    assert!(matches!(
        done.outcome.facts.commit,
        CommitKnowledge::Unknown
    ));
    drop(done);
    assert!(
        !overlay.exists(),
        "overlay file must be deleted after ForceUnmount"
    );
    harness.stop();
}

#[test]
fn mounted_fuse_post_publish_commit_panic_preserves_published_for_force_unmount() {
    assert!(
        Path::new("/dev/fuse").exists(),
        "Linux mount suite requires /dev/fuse"
    );
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR"));
    let fixture = installed::Fixture::new(1, "daemon-fault-fuse-after");
    let store = layerfs_daemon::bootstrap::open_store(
        fixture.config.clone(),
        installed::BINDING,
        installed::CURSOR,
        4,
        2 * 1024 * 1024,
        layerfs_storage::ReservationBlocks::default(),
    )
    .unwrap();
    let harness = mounted::Harness::new(store, &fixture.directory, fixture.branch);
    let token = harness.bind(11);
    let overlay = fixture
        .directory
        .join(format!("{}.sqlite", token.namespace));
    // the abort control binds at Attach only with fusectl mounted
    fusectl::mount();
    let ready = harness.attach(token);
    std::fs::write(Path::new(&ready.directory).join("written.txt"), b"hello").unwrap();

    let outcome = {
        let _guard = arm(FaultPoint::CommitAfterRun);
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            harness
                .service
                .execute_control(&Request::Commit(CommitControl {
                    author: None,
                    token,
                    force: false,
                    message: None,
                    expected: None,
                }))
        }))
    };
    assert!(
        outcome.is_err(),
        "expected injected panic in mounted CommitAfterRun"
    );

    let status = harness
        .service
        .execute_control(&Request::Status(token))
        .unwrap();
    let Reply::Status(state) = status.reply else {
        panic!("unexpected status reply: {:?}", status.reply);
    };
    assert_eq!(state.activity, Activity::LocalFailure);
    let published = state
        .published
        .expect("post-run panic must retain published Commit outcome");

    // Known publication must admit ForceUnmount even with relinquish_unknown=false.
    let forced = harness
        .service
        .execute_control(&Request::ForceUnmount {
            token,
            relinquish_unknown: false,
        })
        .expect("mounted ForceUnmount without relinquish_unknown succeeds when published is known");
    let Reply::ForceUnmounted(done) = forced.reply else {
        panic!("unexpected force reply: {:?}", forced.reply);
    };
    assert_eq!(
        done.outcome.facts.commit,
        CommitKnowledge::Published(Box::new(published))
    );
    drop(done);
    assert!(
        !overlay.exists(),
        "overlay file must be deleted after ForceUnmount"
    );
    harness.stop();
}

#[test]
fn mounted_fuse_teardown_panic_retains_session_and_allows_force_unmount() {
    assert!(
        Path::new("/dev/fuse").exists(),
        "Linux mount suite requires /dev/fuse"
    );
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR"));
    let fixture = installed::Fixture::new(1, "daemon-fault-fuse-unmount");
    let store = layerfs_daemon::bootstrap::open_store(
        fixture.config.clone(),
        installed::BINDING,
        installed::CURSOR,
        4,
        2 * 1024 * 1024,
        layerfs_storage::ReservationBlocks::default(),
    )
    .unwrap();
    let harness = mounted::Harness::new(store, &fixture.directory, fixture.branch);
    let token = harness.bind(12);
    let overlay = fixture
        .directory
        .join(format!("{}.sqlite", token.namespace));
    // the abort control binds at Attach only with fusectl mounted
    fusectl::mount();
    let _ready = harness.attach(token);

    let outcome = {
        let _guard = arm(FaultPoint::TeardownClose);
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            harness
                .service
                .execute_control(&Request::Unmount(UnmountControl {
                    token,
                    discard: true,
                }))
        }))
    };
    assert!(outcome.is_err(), "expected injected panic in TeardownClose");

    let status = harness
        .service
        .execute_control(&Request::Status(token))
        .unwrap();
    let Reply::Status(state) = status.reply else {
        panic!("unexpected status reply: {:?}", status.reply);
    };
    assert_eq!(state.activity, Activity::Uncertain);
    let kernel = state.kernel.expect("retained FUSE session status");
    assert_eq!(kernel.phase, MountPhase::Retained);
    assert!(
        !kernel.detached,
        "pre-detach teardown panic must keep detached=false"
    );
    let retained = harness
        .service
        .retained_kernel(token)
        .unwrap()
        .expect("KernelSession owner must stay retained");
    assert!(
        retained.contains("KernelSession"),
        "expected live KernelSession inside retained custody, got: {retained}"
    );

    let repeated = harness
        .service
        .execute_control(&Request::Unmount(UnmountControl {
            token,
            discard: true,
        }))
        .expect_err("second Unmount must return retained Detach custody");
    assert!(
        matches!(
            &repeated,
            Failure::Retained(custody) if custody.stage == TeardownStage::Detach && !custody.detached
        ),
        "expected Detach retained custody with detached=false, got: {repeated:?}"
    );

    let refused = harness
        .service
        .execute_control(&Request::ForceUnmount {
            token,
            relinquish_unknown: false,
        })
        .expect_err("Uncertain pre-detach FUSE panic still requires relinquish_unknown");
    assert!(
        matches!(&refused, Failure::Kernel(k) if k.code == ControlCode::Unknown),
        "expected ControlCode::Unknown, got: {refused:?}"
    );

    let forced = harness
        .service
        .execute_control(&Request::ForceUnmount {
            token,
            relinquish_unknown: true,
        })
        .expect("ForceUnmount must abort, detach, revoke, and close retained FUSE session");
    let Reply::ForceUnmounted(done) = forced.reply else {
        panic!("unexpected force reply: {:?}", forced.reply);
    };
    assert_eq!(done.outcome.facts.detach, DetachDisposition::Detached);
    assert!(matches!(
        done.outcome.facts.commit,
        CommitKnowledge::Unknown
    ));
    drop(done);
    assert!(
        !overlay.exists(),
        "overlay file must be deleted after ForceUnmount"
    );
    harness.stop();
}

/// The errno of a failed filesystem call.
fn errno(error: io::Error) -> Errno {
    Errno::from_raw(error.raw_os_error().unwrap())
}

/// The installed tree: one file to read.
fn seeded(source: &Path) -> usize {
    std::fs::write(source.join("seed.txt"), b"seed\n").unwrap();
    1
}

/// An installed Store that `build` filled, and a mounted harness over it.
fn mounted_fixture(
    label: &str,
    build: impl FnOnce(&Path) -> usize,
) -> (installed::Fixture, mounted::Harness) {
    std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR"));
    let fixture = installed::Fixture::built(label, build);
    let store = layerfs_daemon::bootstrap::open_store(
        fixture.config.clone(),
        installed::BINDING,
        installed::CURSOR,
        4,
        2 * 1024 * 1024,
        layerfs_storage::ReservationBlocks::default(),
    )
    .unwrap();
    let harness = mounted::Harness::new(store, &fixture.directory, fixture.branch);
    (fixture, harness)
}

#[test]
fn fuse_read_panic_sends_eio_and_refuses_commit_at_commit_kernel() {
    assert!(
        Path::new("/dev/fuse").exists(),
        "Linux mount suite requires /dev/fuse"
    );
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_fixture, harness) = mounted_fixture("daemon-fault-fuse-read", seeded);
    let token = harness.bind(13);
    // the abort control binds at Attach only with fusectl mounted
    fusectl::mount();
    let ready = harness.attach(token);
    let mut seed = File::open(Path::new(&ready.directory).join("seed.txt")).unwrap();
    let _guard = arm(FaultPoint::FuseReadPanic);
    let refused = seed
        .read(&mut [0; 16])
        .expect_err("a panicked READ is answered EIO");
    assert_eq!(errno(refused), Errno::EIO);
    drop(seed);

    let refused = |what: &str| {
        assert_eq!(
            request_retained::commit_kernel(harness.try_commit(token)),
            "mounted FUSE session retains a failed or panicked request",
            "{what}: Commit must refuse at commit:kernel"
        );
        let state = harness.status(token);
        assert_eq!(
            state.activity,
            Activity::Idle,
            "{what}: a refused Commit keeps no custody"
        );
        assert!(state.published.is_none(), "{what}: nothing was published");
    };
    refused("a clean Workspace's Commit");
    request_retained::create_local(&harness.service, token, "local.txt");
    refused("a dirty Workspace's Commit");
    harness.stop_retained();
}

#[test]
fn fuse_writeback_write_panic_during_fsync_fails_commit_at_commit_writeback() {
    assert!(
        Path::new("/dev/fuse").exists(),
        "Linux mount suite requires /dev/fuse"
    );
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_fixture, harness) = mounted_fixture("daemon-fault-fuse-writeout", seeded);
    let token = harness.bind(14);
    // the abort control binds at Attach only with fusectl mounted
    fusectl::mount();
    let Reply::Ready(ready) = harness.try_attach_with(token, true).unwrap().reply else {
        panic!("unexpected writeback attach reply");
    };
    let ready = *ready;
    let written = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(Path::new(&ready.directory).join("written.txt"))
        .unwrap();
    // The kernel's writeback cache holds the bytes until the Commit's drain.
    written
        .write_all_at(b"written through the writeback cache\n", 0)
        .unwrap();
    let _guard = arm(FaultPoint::FuseWriteoutPanic);
    let refused = harness
        .try_commit(token)
        .expect_err("a panicked write-out fails the Commit's drain");
    let Failure::Kernel(kernel) = &refused else {
        panic!("expected Failed at commit:writeback: {refused:?}");
    };
    assert_eq!(
        (kernel.code, kernel.phase),
        (ControlCode::Failed, "commit:writeback"),
        "{refused:?}"
    );
    assert!(
        kernel.detail.contains("written.txt"),
        "the refusal names the file whose write-out panicked: {refused:?}"
    );
    let state = harness.status(token);
    assert_eq!(
        state.activity,
        Activity::Idle,
        "a refused Commit keeps no custody"
    );
    drop(written);
    harness.stop_retained();
}

#[test]
fn fuse_post_applied_mutation_panic_wakes_commit_in_capture_and_force_unmount_stops_at_requests() {
    assert!(
        Path::new("/dev/fuse").exists(),
        "Linux mount suite requires /dev/fuse"
    );
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_fixture, harness) = mounted_fixture("daemon-fault-fuse-capture", seeded);
    let token = harness.bind(15);
    // the abort control binds at Attach only with fusectl mounted
    fusectl::mount();
    let ready = harness.attach(token);
    let route = harness
        .service
        .operation(token)
        .unwrap()
        .workspace()
        .route();
    let ws_client = harness.owner.client().workspace_client(route).unwrap();
    request_retained::create_local(&harness.service, token, "local.txt");

    // MKDIR applied its change, which owes a reply attempt until the request
    // is answered: the Capture of a Commit waits for it.
    let pause = arm_pause(PauseSite::MountMutateAfterApplied);
    let making = std::thread::spawn(move || {
        std::fs::create_dir(Path::new(&ready.directory).join("made")).map_err(errno)
    });
    pause.entered();
    let service = harness.service.clone();
    let committing = std::thread::spawn(move || {
        service.execute_control(&Request::Commit(CommitControl {
            author: None,
            token,
            force: false,
            message: None,
            expected: None,
        }))
    });
    assert!(
        request_retained::capture_parked(&ws_client, &committing),
        "the Commit must wait in its Capture readiness"
    );

    pause.panic_now();
    let woke = Instant::now();
    let commit = request_retained::answered("the parked Commit", committing);
    assert!(
        woke.elapsed() < Duration::from_secs(5),
        "the panicked request must wake the parked Commit at once"
    );
    assert_eq!(
        request_retained::commit_kernel(commit),
        "workspace mount retained a failed or panicked kernel request"
    );
    assert_eq!(
        request_retained::answered("the panicked mutation's caller", making).map(|_| ()),
        Err(Errno::EIO)
    );
    let state = harness.status(token);
    assert_eq!(state.activity, Activity::Idle, "no Commit custody leaks");
    assert!(state.published.is_none());

    let kept = harness
        .try_force(token, false)
        .expect_err("a retained request stops the forced drain");
    assert!(
        matches!(
            &kept,
            Failure::Retained(custody)
                if custody.stage == TeardownStage::Requests && !custody.detached
        ),
        "expected Retained custody at Requests, still mounted: {kept:?}"
    );
    let repeated_clean = harness
        .service
        .execute_control(&Request::Unmount(UnmountControl {
            token,
            discard: false,
        }))
        .expect_err("non-discard Unmount on retained dirty session must keep Retained custody");
    assert!(
        matches!(
            &repeated_clean,
            Failure::Retained(custody)
                if custody.stage == TeardownStage::Requests && !custody.detached
        ),
        "expected Retained custody on non-discard Unmount, got: {repeated_clean:?}"
    );
    harness.stop_retained();
}

/// A mount the kernel ends from outside (a user's unmount, an abort) with no
/// request retained holds nothing a Commit cannot capture: the Commit
/// answers, so uncommitted work is not lost behind a refusal that only a
/// discard could pass.
#[test]
fn fuse_mount_unmounted_from_outside_with_nothing_retained_keeps_commit_available() {
    assert!(
        Path::new("/dev/fuse").exists(),
        "Linux mount suite requires /dev/fuse"
    );
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_fixture, harness) = mounted_fixture("daemon-fault-fuse-outside-unmount", seeded);
    let token = harness.bind(16);
    // the abort control binds at Attach only with fusectl mounted
    fusectl::mount();
    let ready = harness.attach(token);
    std::fs::write(
        Path::new(&ready.directory).join("written.txt"),
        b"written before the mount ended\n",
    )
    .unwrap();

    // The kernel ends the connection, as `fusermount -u` does: the receive
    // loops exit and the session refuses further receives.
    let status = Command::new("umount")
        .arg(&ready.directory)
        .stdin(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "umount {}: {status:?}", ready.directory);
    assert!(mounted::mount_entry(&ready.directory).is_none());
    let work = || {
        harness
            .status(token)
            .kernel
            .expect("the ended session's status")
            .work
            .expect("the ended session's work")
    };
    mounted::until("the ended connection's loops joined", || {
        let work = work();
        work.loops_joined == work.loops_configured
    });
    let work = work();
    assert_eq!(
        (work.active, work.retained),
        (0, 0),
        "nothing of the ended mount is held"
    );

    // The Commit captures what the mount published before it ended.
    let committed = harness
        .try_commit(token)
        .expect("a mount that ended with nothing retained refuses no Commit");
    assert!(
        matches!(committed.reply, Reply::Committed(_)),
        "an uncommitted change makes a Commit: {:?}",
        committed.reply
    );
    assert_eq!(harness.status(token).activity, Activity::Idle);
    harness.stop();
}
