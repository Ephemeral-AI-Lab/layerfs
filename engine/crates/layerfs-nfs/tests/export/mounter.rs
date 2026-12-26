//! The native macOS client must not send atime updates the export ignores,
//! and a Commit with the default export flush (the export volume's own
//! `sync_volume_np` on macOS) runs when that flush succeeds and is refused,
//! with nothing committed, when it fails.
#![cfg(target_os = "macos")]
use crate::client;
use crate::rig;
use client::Client;
use layerfs_daemon::workspace::{
    Configured, ExportServing, ExportServingConfig, Failure, Helper, Mounter,
};
use layerfs_history::WorkspaceId;
use layerfs_protocol::daemon::{CommitControl, ControlCode, Reply, Request, UnmountControl};
use std::{
    fs,
    net::{Ipv4Addr, SocketAddr},
    path::Path,
    sync::Arc,
    time::Duration,
};

#[test]
fn host_mount_disables_access_time_updates() {
    let mounter = Mounter::host();
    let options = mounter
        .mount
        .0
        .windows(2)
        .find(|pair| pair[0] == "-o")
        .expect("mount options");
    assert!(options[1].split(',').any(|option| option == "noatime"));
    // Keep the existing attribute-cache contract; no global noac tradeoff.
    assert!(options[1].split(',').any(|option| option == "actimeo=60"));
    assert!(options[1].split(',').any(|option| option == "dsize=131072"));
    assert!(options[1].split(',').any(|option| option == "readahead=64"));
}

#[test]
fn default_flush_commits_with_the_export_volume_and_refuses_without_it() {
    // What this observes, and what it cannot: the Workspace is driven through
    // this test's own NFS RPC client, so the host's mount client holds no
    // writeback for the flush to push and the syscall leaves no trace here.
    // The two Commits below therefore check the contract that is observable:
    // a flush that succeeds (`sync_volume_np` of the live directory) lets
    // the Commit run, and one that fails (`ENOENT` after the directory is
    // removed) refuses it as `Failed` at `commit:flush`, before it runs, and
    // leaves the Workspace idle. `sync_volume_wait`'s `Ok`/error is covered
    // where it lives, by `layerfs-os`'s `process_identity` test.
    let base = std::env::temp_dir().join(format!("layerfs-nfs-mounter-{}", std::process::id()));
    let source = base.join("src");
    let work = base.join("work");
    let mounts = base.join("mounts");
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("README.md"), b"base\n").unwrap();
    fs::create_dir_all(&mounts).unwrap();

    let rig = rig::Rig::new(&source, &work, Duration::from_secs(60));
    let noop = Helper(vec!["sh".into(), "-c".into(), "true".into()]);
    let mounter = Mounter {
        mount: noop.clone(),
        unmount: noop.clone(),
        force: noop,
        flush: None,
        configured: Configured::default(),
    };
    let export = Arc::new(ExportServing::start(ExportServingConfig::new(
        mounts.clone(),
        501,
        20,
        mounter,
    )));
    let service = rig.service(export);
    let workspace = WorkspaceId::from_authority([41; 32]).unwrap();
    let token = match service
        .execute_control(&Request::Mount {
            workspace,
            branch: rig.branch,
        })
        .unwrap()
        .reply
    {
        Reply::Bound { token, .. } => token,
        other => panic!("{other:?}"),
    };
    let ready = match service
        .execute_control(&Request::Attach(token))
        .unwrap()
        .reply
    {
        Reply::Ready(ready) => *ready,
        other => panic!("{other:?}"),
    };
    let port = u16::try_from(ready.receipt.mount_id).unwrap();
    let mut nfs = Client::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port)), 501, 20);
    let root = nfs.mnt("/");

    // 1. Live export directory: the default flush is the volume's own
    // `sync_volume_np`, which succeeds; the Commit runs.
    let f1 = nfs.touch(&root, b"one.txt", 0o644).unwrap();
    nfs.write_all(&f1.handle, 0, b"first\n", 6);
    assert!(Path::new(&ready.directory).is_dir());
    match service
        .execute_control(&Request::Commit(CommitControl {
            caller: None,
            token,
            force: false,
            message: Some("first".into()),
            expected: None,
        }))
        .unwrap()
        .reply
    {
        Reply::Committed(_) => {}
        other => panic!("{other:?}"),
    }

    // 2. Missing export directory: `sync_volume_np` answers `ENOENT`; the
    // Commit is refused before it runs instead of skipping the writeback.
    let f2 = nfs.touch(&root, b"two.txt", 0o644).unwrap();
    nfs.write_all(&f2.handle, 0, b"second\n", 7);
    fs::remove_dir_all(&ready.directory).unwrap();
    assert!(!Path::new(&ready.directory).exists());
    match service.execute_control(&Request::Commit(CommitControl {
        caller: None,
        token,
        force: false,
        message: Some("second".into()),
        expected: None,
    })) {
        Err(Failure::Kernel(failure)) => {
            assert_eq!(
                (failure.code, failure.phase),
                (ControlCode::Failed, "commit:flush"),
                "{}",
                failure.detail
            );
            assert!(
                failure.detail.contains("sync_volume_np"),
                "{}",
                failure.detail
            );
        }
        Ok(outcome) => panic!("the Commit ran without its flush: {:?}", outcome.reply),
        Err(other) => panic!("{other:?}"),
    }

    fs::create_dir_all(&ready.directory).unwrap();
    drop(nfs);
    match service
        .execute_control(&Request::Unmount(UnmountControl {
            token,
            discard: true,
        }))
        .unwrap()
        .reply
    {
        Reply::Unmounted(unmounted) => assert_eq!(unmounted, token),
        other => panic!("{other:?}"),
    }
    let released = service.export_released(token).unwrap();
    drop(service);
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn configured_unmount_runs_helper_even_with_host_words() {
    let base = std::env::temp_dir().join(format!("layerfs-nfs-mounter-cfg-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(base.join("src")).unwrap();
    fs::create_dir_all(base.join("mounts")).unwrap();
    fs::write(base.join("src/README.md"), b"base\n").unwrap();
    let table = base.join("mount.table");

    // 1. `configured.unmount = true` with `Mounter::host().unmount` words must spawn
    // `/sbin/umount` instead of running `direct.rs` in-process.
    let rig = rig::Rig::new(
        &base.join("src"),
        &base.join("work1"),
        Duration::from_secs(15),
    );
    let mut cfg = ExportServingConfig::new(
        base.join("mounts"),
        501,
        20,
        Mounter {
            mount: Helper(vec![
                "sh".into(),
                "-c".into(),
                format!("echo '{{dir}}' > {}", table.display()),
            ]),
            unmount: Mounter::host().unmount,
            force: Helper::words("true").unwrap(),
            flush: None,
            configured: Configured {
                mount: false,
                unmount: true,
                force: false,
            },
        },
    );
    cfg.mount_table = Some(table.clone());
    let service = rig.service(Arc::new(ExportServing::start(cfg)));
    let workspace = WorkspaceId::from_authority([42; 32]).unwrap();
    let Reply::Bound { token, .. } = service
        .execute_control(&Request::Mount {
            workspace,
            branch: rig.branch,
        })
        .unwrap()
        .reply
    else {
        panic!("expected Bound");
    };
    service.execute_control(&Request::Attach(token)).unwrap();
    let err = service
        .execute_control(&Request::Unmount(UnmountControl {
            token,
            discard: true,
        }))
        .unwrap_err();
    match err {
        Failure::Retained(custody) => {
            assert!(
                custody.detail.contains("exit status:"),
                "configured unmount should run /sbin/umount subprocess: {}",
                custody.detail
            );
            assert!(custody.force_admitted);
        }
        other => panic!("expected Retained from /sbin/umount subprocess, got {other:?}"),
    }
    fs::remove_file(&table).unwrap();
    service
        .execute_control(&Request::ForceUnmount {
            token,
            relinquish_unknown: false,
        })
        .unwrap();
    let released = service.export_released(token).unwrap();
    drop(service);
    assert_eq!(rig.stop(released).1, 0);

    // 2. `configured.unmount = false` with the exact same `Mounter::host().unmount`
    // words runs `direct.rs` -> `unmount_checked`, which sees `Gone` and finishes.
    let rig2 = rig::Rig::new(
        &base.join("src"),
        &base.join("work2"),
        Duration::from_secs(15),
    );
    let mut cfg2 = ExportServingConfig::new(
        base.join("mounts"),
        501,
        20,
        Mounter {
            mount: Helper::words("true").unwrap(),
            unmount: Mounter::host().unmount,
            force: Helper::words("true").unwrap(),
            flush: None,
            configured: Configured::default(),
        },
    );
    cfg2.mount_table = Some(table);
    let service2 = rig2.service(Arc::new(ExportServing::start(cfg2)));
    let workspace2 = WorkspaceId::from_authority([43; 32]).unwrap();
    let Reply::Bound { token: token2, .. } = service2
        .execute_control(&Request::Mount {
            workspace: workspace2,
            branch: rig2.branch,
        })
        .unwrap()
        .reply
    else {
        panic!("expected Bound");
    };
    service2.execute_control(&Request::Attach(token2)).unwrap();
    match service2
        .execute_control(&Request::Unmount(UnmountControl {
            token: token2,
            discard: true,
        }))
        .unwrap()
        .reply
    {
        Reply::Unmounted(unmounted) => assert_eq!(unmounted, token2),
        other => panic!("expected Unmounted from in-process direct unmount, got {other:?}"),
    }
    let released2 = service2.export_released(token2).unwrap();
    drop(service2);
    assert_eq!(rig2.stop(released2).1, 0);
    fs::remove_dir_all(&base).unwrap();
}
