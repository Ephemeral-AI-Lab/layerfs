//! The APFSX merged-install full-reset fallback, forced through a
//! `daemon-fault` switch on a real Lazy HTTP mount:
//! `cargo test -p layerfs-daemon --features daemon-fault --test daemon_fault_apfs`
#![cfg(feature = "daemon-fault")]
#![cfg(target_os = "macos")]

#[allow(dead_code)]
#[path = "support/apfs_merge.rs"]
mod apfs_merge;
#[allow(dead_code)]
#[path = "support/install/control_fixture.rs"]
mod fixture;
#[allow(dead_code)]
#[path = "support/install/host.rs"]
mod support;

use apfs_merge::{apfs_service, bind, branch_of, commit, commit_other, ino, mount, read};
use fixture::Fixture;
use layerfs_daemon::application::internals::apfs::lazy_oracle_enabled;
use layerfs_daemon::workspace::fault::{arm, FaultPoint};
use layerfs_history::CommitOutcome;
use layerfs_protocol::daemon::Reply;
use std::fs::{self, File};
use std::io::Write;

#[test]
fn unprovable_merged_install_takes_the_full_reset_and_later_commits_work() {
    let f = Fixture::new("apfs-fault-reset");
    let branch = branch_of(&f);

    // A root over 160 MiB, so the next mount attaches Lazy HTTP.
    let seed = apfs_service(&f, "mounts1");
    let (guard, root) = mount(&seed, branch, 211);
    let token = guard.token.unwrap();
    fs::create_dir_all(root.join("big")).unwrap();
    let chunk = vec![b'B'; 1024 * 1024];
    for name in ["b0.bin", "b1.bin", "b2.bin"] {
        let mut out = File::create(root.join("big").join(name)).unwrap();
        for _ in 0..60 {
            out.write_all(&chunk).unwrap();
        }
    }
    fs::create_dir_all(root.join("keep/deep")).unwrap();
    fs::write(root.join("keep/deep/a.txt"), b"a\n").unwrap();
    fs::write(root.join("keep/stable.txt"), b"stable\n").unwrap();
    fs::write(root.join("gone.txt"), b"gone\n").unwrap();
    let first = commit(&seed, token, "seed").unwrap();
    assert!(
        matches!(first, Reply::Committed(CommitOutcome::Committed { .. })),
        "{first:?}"
    );
    drop(guard);
    drop(seed);
    let _ = fs::remove_dir_all(f.host.directory.join("apfs-cache/roots"));

    let service = apfs_service(&f, "mounts2");
    let (guard, root) = mount(&service, branch, 212);
    let token = guard.token.unwrap();
    assert_eq!(
        lazy_oracle_enabled(&service, token),
        Some(true),
        "the mount is not Lazy HTTP"
    );
    let stable = ino(&root.join("keep/stable.txt"));

    let other = bind(&f, branch, 213);
    let (work, scratch) = (f.host.directory.join("w2"), f.host.directory.join("s2"));
    fs::create_dir_all(work.join("keep/deep")).unwrap();
    fs::create_dir_all(&scratch).unwrap();
    fs::write(work.join("keep/deep/a.txt"), b"a\n").unwrap();
    commit_other(&other, &work, &scratch, |w| {
        fs::write(w.join("other.txt"), b"other\n").unwrap();
        fs::write(w.join("keep/deep/a.txt"), b"a2\n").unwrap();
    });

    fs::remove_file(root.join("gone.txt")).unwrap();
    fs::write(root.join("mine.txt"), b"mine\n").unwrap();
    let merged = {
        let _fault = arm(FaultPoint::ApfsReconcileUnprovable);
        commit(&service, token, "merge").unwrap()
    };
    assert!(matches!(merged, Reply::MergeCommitted(_)), "{merged:?}");

    // The full reset rewrote even the paths neither writer changed.
    assert_ne!(ino(&root.join("keep/stable.txt")), stable);
    assert_eq!(read(&root.join("keep/stable.txt")), "stable\n");
    assert_eq!(read(&root.join("keep/deep/a.txt")), "a2\n");
    assert_eq!(read(&root.join("other.txt")), "other\n");
    assert_eq!(read(&root.join("mine.txt")), "mine\n");
    assert!(!root.join("gone.txt").exists());
    for name in ["b0.bin", "b1.bin", "b2.bin"] {
        assert_eq!(
            fs::metadata(root.join("big").join(name)).unwrap().len(),
            60 << 20
        );
    }
    assert_eq!(
        lazy_oracle_enabled(&service, token),
        Some(false),
        "the full reset must disable the lazy oracle"
    );

    // The reset Manifest describes the tree: Commits after it work.
    let again = commit(&service, token, "nothing changed").unwrap();
    assert!(
        matches!(again, Reply::Committed(CommitOutcome::UpToDate { .. })),
        "{again:?}"
    );
    fs::write(root.join("keep/deep/a.txt"), b"a3\n").unwrap();
    let next = commit(&service, token, "after reset").unwrap();
    assert!(
        matches!(next, Reply::Committed(CommitOutcome::Committed { .. })),
        "{next:?}"
    );
    let again = commit(&service, token, "nothing changed again").unwrap();
    assert!(
        matches!(again, Reply::Committed(CommitOutcome::UpToDate { .. })),
        "{again:?}"
    );

    drop(guard);
    other.close().unwrap();
    drop(service);
    f.cleanup();
}
