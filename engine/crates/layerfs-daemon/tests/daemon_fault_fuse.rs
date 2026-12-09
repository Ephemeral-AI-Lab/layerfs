//! Linux `/dev/fuse` injected-panic recovery tests (`#214`), compiled when
//! `daemon-fault` is enabled and run in the mount suite.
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

use layerfs_daemon::workspace::fault::{arm, FaultPoint};
use layerfs_daemon::workspace::Failure;
use layerfs_protocol::daemon::{
    Activity, CommitControl, CommitKnowledge, ControlCode, DetachDisposition, MountPhase, Reply,
    Request, TeardownStage, UnmountControl,
};
use std::path::Path;
use std::sync::Mutex;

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
                    caller: None,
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
                    caller: None,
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
