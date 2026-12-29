//! A failed drain after a same-call fold remains visible to unmount and Commit.
use crate::{
    bounded_unmount, bytes_seeded, commit_through, put, quota, refusal_text, rig::root, rw,
    scratch, setup_profiled,
};
use layerfs_daemon::workspace::Failure;
use layerfs_protocol::daemon::{Activity, ControlCode};

const WRITTEN: usize = 1 << 20;

#[test]
fn a_failed_fsync_after_fold_refuses_unmount_and_commit() {
    // fewer free pages than one WRITE needs: each write-out of `big` is refused
    let (rig, b, d) = setup_profiled("wb4-custody-drain", quota(28), &scratch, &crate::line1);
    let token = d.a.token;
    let state = || rig.harness.status(token).activity;
    assert_eq!(
        state(),
        Activity::Idle,
        "fold completed in the publishing Commit"
    );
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
    assert_eq!(state(), Activity::Idle, "no pending repair");
    // new dirty bytes for the Commit drain to meet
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
        "the Commit drain does not refuse: {answers:?}"
    );
    assert_eq!(state(), Activity::Idle, "no pending repair: {answers:?}");
    drop(big);
    let _ = rig.harness.try_unmount(token);
    rig.harness.unmount(&b);
    rig.finish();
}
