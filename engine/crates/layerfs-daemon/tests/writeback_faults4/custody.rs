//! A failed drain `fsync` while a published, not installed Commit is in
//! custody: a normal unmount refuses at `unmount:drain` and keeps the
//! custody; the drain before a Commit's resolution does not refuse, so the
//! custody resolves and the Commit refuses for the record instead.
use crate::{
    bounded_unmount, bytes_seeded, commit_through, put, quota, refusal_text, rig::root, rw,
    scratch, setup_profiled,
};
use layerfs_daemon::workspace::Failure;
use layerfs_protocol::daemon::{Activity, ControlCode};

const WRITTEN: usize = 1 << 20;

#[test]
fn a_failed_fsync_with_custody_refuses_the_unmount_and_not_the_resolution() {
    // fewer free pages than one WRITE needs: each write-out of `big` is refused
    let (rig, b, d) = setup_profiled("wb4-custody-drain", quota(28), &scratch, &crate::line1);
    let token = d.a.token;
    let state = || rig.harness.status(token).activity;
    assert_eq!(state(), Activity::LocalFailure, "published, not installed");
    let big = rw(&root(&d.a).join("big.bin"));
    put(&big, 0, &bytes_seeded(92, WRITTEN));
    let unmount = bounded_unmount(&rig, token, false, "s20 normal unmount");
    match &unmount {
        Err(Failure::Kernel(kernel)) => {
            assert_eq!(
                (kernel.code, kernel.phase),
                (ControlCode::Failed, "unmount:drain"),
                "{kernel:?}"
            );
            assert!(kernel.detail.contains("big.bin"), "{kernel:?}");
        }
        _ => panic!(
            "expected Failed at unmount:drain: {}",
            refusal_text(&unmount)
        ),
    }
    assert_eq!(state(), Activity::LocalFailure, "custody kept");
    // new dirty bytes for the resolution's drain to meet
    put(&big, WRITTEN as u64, &bytes_seeded(93, WRITTEN));
    drop(d.fd);
    let (done, answers) = commit_through(&rig, token, 3, "s20 commit");
    match &done {
        Err(Failure::Kernel(kernel)) => {
            assert_eq!(
                (kernel.code, kernel.phase),
                (ControlCode::Failed, "commit:writeback"),
                "{kernel:?}"
            );
            assert!(kernel.detail.contains("big.bin"), "{kernel:?}");
        }
        _ => panic!("expected Failed at commit:writeback: {answers:?}"),
    }
    assert!(
        answers
            .iter()
            .all(|answer| !answer.contains("commit:drain")),
        "the resolution's drain does not refuse: {answers:?}"
    );
    assert_eq!(state(), Activity::Idle, "the custody resolved: {answers:?}");
    drop(big);
    let _ = rig.harness.try_unmount(token);
    rig.harness.unmount(&b);
    rig.finish();
}
