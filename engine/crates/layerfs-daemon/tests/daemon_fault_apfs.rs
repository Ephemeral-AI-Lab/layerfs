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
use layerfs_daemon::workspace::{ExportServing, ExportServingConfig, Failure, Helper, Mounter};
use layerfs_history::CommitOutcome;
use layerfs_protocol::daemon::{
    Activity, DetachDisposition, MountPhase, Reply, Request, TeardownStage, UnmountControl,
};
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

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

fn mount_fstype(dir: &Path) -> String {
    let real = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let out = Command::new("/sbin/mount").output().unwrap();
    let needle = format!(" on {} (", real.display());
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find(|line| line.contains(&needle))
        .unwrap_or_default()
        .to_owned()
}

fn attached_images_under(root: &Path) -> Vec<String> {
    let real = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let out = Command::new("/usr/bin/hdiutil")
        .arg("info")
        .output()
        .unwrap();
    let raw_needle = root.to_string_lossy();
    let real_needle = real.to_string_lossy();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| {
            line.starts_with("image-path")
                && (line.contains(raw_needle.as_ref()) || line.contains(real_needle.as_ref()))
        })
        .map(str::to_owned)
        .collect()
}

fn wait_until_gone(mut check: impl FnMut() -> bool, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn apfs_config(root: &Path, mounts: &str) -> ExportServingConfig {
    let mounts = root.join(mounts);
    fs::create_dir_all(&mounts).unwrap();
    let helper = Helper(vec!["/usr/bin/true".into()]);
    let mut cfg = ExportServingConfig::new(
        mounts,
        nix::unistd::getuid().as_raw(),
        nix::unistd::getgid().as_raw(),
        Mounter {
            mount: helper.clone(),
            unmount: helper.clone(),
            force: helper,
            ..Mounter::host()
        },
    );
    cfg.enable_apfs(root.join("apfs-cache"), root.join("apfs"));
    cfg
}

#[test]
fn force_unmount_non_ebusy_failure_retains_record_and_recovers() {
    let f = Fixture::new("apfs-fault-unmount");
    let branch = branch_of(&f);
    let service = apfs_service(&f, "mounts");
    let (mut guard, root) = mount(&service, branch, 221);
    let token = guard.token.unwrap();
    let overlay = f.host.directory.join(format!("{}.sqlite", token.namespace));

    assert!(
        mount_fstype(&root).contains("(apfs,"),
        "expected APFS mount"
    );
    assert!(overlay.is_file(), "expected overlay file");
    assert!(
        !attached_images_under(&f.host.directory).is_empty(),
        "expected attached APFSX disk image"
    );

    // 1. EBUSY on ForceUnmount keeps Busy retained custody and stays restartable.
    let busy_err = {
        let _fault = arm(FaultPoint::ApfsForceUnmountEbusy);
        service
            .execute_control(&Request::ForceUnmount {
                token,
                relinquish_unknown: false,
            })
            .expect_err("EBUSY force unmount must fail Retained")
    };
    match &busy_err {
        Failure::Retained(custody) => {
            assert_eq!(custody.stage, TeardownStage::Detach);
            assert!(!custody.detached);
            assert_eq!(
                custody.forced.as_ref().map(|facts| facts.detach),
                Some(DetachDisposition::Busy)
            );
        }
        other => panic!("expected Retained(Busy), got {other:?}"),
    }
    assert!(overlay.is_file());
    assert!(mount_fstype(&root).contains("(apfs,"));

    // 2. Non-EBUSY (EPERM) on ForceUnmount must NOT report Detached/Unmounted:
    //    it must retain custody with DetachDisposition::Failed and keep records/mount intact.
    let perm_err = {
        let _fault = arm(FaultPoint::ApfsForceUnmountEperm);
        service
            .execute_control(&Request::ForceUnmount {
                token,
                relinquish_unknown: false,
            })
            .expect_err("EPERM force unmount must fail Retained, not Detached")
    };
    match &perm_err {
        Failure::Retained(custody) => {
            assert_eq!(custody.stage, TeardownStage::Detach);
            assert!(!custody.detached);
            assert_eq!(
                custody.forced.as_ref().map(|facts| facts.detach),
                Some(DetachDisposition::Failed)
            );
            assert!(
                custody.detail.contains("Operation not permitted"),
                "expected EPERM detail, got: {}",
                custody.detail
            );
        }
        other => panic!("expected Retained(Failed), got {other:?}"),
    }

    // Status, retained export, overlay file, mount point and attached disk are all preserved.
    let Reply::Status(state) = service
        .execute_control(&Request::Status(token))
        .unwrap()
        .reply
    else {
        panic!("expected Status reply");
    };
    assert_eq!(state.activity, Activity::Uncertain);
    let kernel = state.kernel.expect("expected retained kernel status");
    assert_eq!(kernel.phase, MountPhase::Retained);
    assert!(!kernel.detached);
    assert!(service.retained_export(token).unwrap().is_some());
    assert!(
        overlay.is_file(),
        "overlay must stay on failed force unmount"
    );
    assert!(
        mount_fstype(&root).contains("(apfs,"),
        "mount point must still be mounted"
    );
    assert!(
        !attached_images_under(&f.host.directory).is_empty(),
        "disk image must still be attached"
    );

    // Subsequent Unmount / ForceUnmount keep the Failed custody untouched.
    let repeat_err = service
        .execute_control(&Request::Unmount(UnmountControl {
            token,
            discard: true,
        }))
        .expect_err("subsequent Unmount must keep Retained custody");
    assert!(matches!(
        &repeat_err,
        Failure::Retained(custody)
            if custody.stage == TeardownStage::Detach
                && !custody.detached
                && custody.forced.as_ref().map(|facts| facts.detach) == Some(DetachDisposition::Failed)
    ));

    // 3. Recovery: drop daemon service, unmount cleanly, and run ExportServing::reclaim().
    guard.token = None;
    drop(guard);
    drop(service);
    layerfs_os::process::unmount_path(&root, false).unwrap();
    let _ = ExportServing::start(apfs_config(&f.host.directory, "mounts")).reclaim();
    assert!(mount_fstype(&root).is_empty(), "mount leaked after reclaim");
    assert!(
        attached_images_under(&f.host.directory).is_empty(),
        "disk image leaked after reclaim"
    );
    assert!(!f.host.directory.join("apfs").exists());

    // 4. Success path: normal ForceUnmount with no fault tears down cleanly.
    std::thread::sleep(Duration::from_secs(15));
    let service2 = apfs_service(&f, "mounts2");
    let (mut guard2, root2) = mount(&service2, branch, 222);
    let token2 = guard2.token.unwrap();
    let overlay2 = f
        .host
        .directory
        .join(format!("{}.sqlite", token2.namespace));
    fs::write(root2.join("dirty.txt"), b"temp\n").unwrap();

    let ok = service2
        .execute_control(&Request::ForceUnmount {
            token: token2,
            relinquish_unknown: true,
        })
        .expect("normal ForceUnmount must succeed");
    guard2.token = None;
    let Reply::ForceUnmounted(done) = ok.reply else {
        panic!("expected ForceUnmounted, got {:?}", ok.reply);
    };
    assert_eq!(done.outcome.facts.detach, DetachDisposition::Detached);
    assert!(
        !overlay2.is_file(),
        "successful ForceUnmount must delete overlay"
    );
    drop(guard2);
    drop(service2);
    wait_until_gone(
        || mount_fstype(&root2).is_empty() && attached_images_under(&f.host.directory).is_empty(),
        "normal ForceUnmount eject",
    );
    let _ = fs::remove_dir_all(&root2);
    f.cleanup();
}
