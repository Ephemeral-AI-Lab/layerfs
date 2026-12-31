//! Real kernel mount: the first execution of forced teardown. The control
//! filesystem is mounted by the test before Attach, so the connection's abort
//! control is bound; one idle Workspace is then forced. Counted work only.
//!
//! The safety rule of `support/fusectl.rs` binds this file: nothing here
//! writes under `/sys/fs/fuse/connections` or reads another connection.
#![cfg(target_os = "linux")]
use crate::fusectl;
// Compiled here so the support builds with the product; track P4 executes it.
use crate::mounted;
use crate::rig;
use crate::support::{assert_drained, session};
use layerfs_daemon::workspace::Failure;
use layerfs_protocol::daemon::{
    AbortDisposition, Activity, CommitKnowledge, ControlCode, ForcedCleanup, Reply, Request,
};
use mounted::{mount_entry, until, COMMAND};
use rig::{bash_in, passed, root, Rig};
use std::fs;

#[test]
fn an_idle_workspace_is_forced_with_one_abort_and_one_detach() {
    fusectl::mount();
    let rig = Rig::new("forced-smoke");
    let ready = rig.mount(1);
    assert!(ready.receipt.abort_bound, "{:?}", ready.receipt);
    let connection = fusectl::own(&ready);
    assert!(connection.exists());
    let mount = root(&ready).to_owned();
    // An ordinary process, never registered with the daemon, writes one file
    // and exits before the teardown: the Workspace is idle and unreferenced.
    let script = "printf 'forced\\n' > smoke.txt && cat smoke.txt";
    passed(&bash_in(COMMAND, &mount, script), "external write");
    assert_eq!(fs::read(mount.join("smoke.txt")).unwrap(), b"forced\n");
    let before = rig.harness.status(ready.token);
    assert_eq!(before.activity, Activity::Idle);
    assert!(rig.harness.mounted(ready.token));
    let observer = session(&rig.harness, ready.token);
    println!(
        "FORCED_SMOKE before: abort_bound={} minor={} waiting={} work={:?}",
        ready.receipt.abort_bound,
        connection.minor,
        connection.waiting(),
        rig.harness.mount_work(ready.token)
    );
    let done = rig
        .harness
        .try_unmount(ready.token)
        .unwrap_or_else(|failure| panic!("forced unmount: {failure:?}"));
    let Reply::ForceUnmounted(outcome) = &done.reply else {
        panic!("forced unmount replied {:?}", done.reply);
    };
    assert_eq!(outcome.token, ready.token);
    println!("FORCED_SMOKE outcome={outcome:?}");
    // The drain receipt carries the loops' original exit and the one removal.
    println!("FORCED_SMOKE receipt={:?}", done.kernel);

    assert_eq!(outcome.abort, AbortDisposition::Written);
    assert_eq!(outcome.commit, CommitKnowledge::Absent);
    // Which cleanup state is read depends on maintenance turns; only that the
    // one observation was made is asserted.
    assert_ne!(outcome.cleanup, ForcedCleanup::Unobserved);
    assert!(done.observation_failure.is_none());

    let drained = done.kernel.as_ref().expect("drain receipt");
    assert_eq!(
        (drained.work.active, drained.work.retained),
        (0, 0),
        "{:?}",
        drained.work
    );
    assert!(drained.outcome.is_some() && drained.pending.is_none());
    assert_drained(&observer);
    // Independent kernel observations: no mount row, no directory, and the
    // test's own connection is gone from the control filesystem.
    assert!(mount_entry(&ready.directory).is_none());
    assert!(!mount.exists());
    until("own connection directory removed", || !connection.exists());
    // The incarnation left routing: every later call finds nothing.
    for request in [
        Request::RevokeForUnmount(ready.token),
        Request::Status(ready.token),
        Request::attach(ready.token),
    ] {
        assert!(
            matches!(
                rig.harness.service.execute_control(&request),
                Err(Failure::Rejected(ControlCode::Missing, _))
            ),
            "{request:?}"
        );
    }
    println!(
        "FORCED_SMOKE after: mount_row=None directory=absent own_connection=absent token=Missing cleanup={:?}",
        outcome.cleanup
    );
    drop(done);
    // Asserts no mount lane, queued, running or retained request remains.
    rig.finish();
}
