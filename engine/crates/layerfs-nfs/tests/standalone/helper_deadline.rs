//! Real control Service with process helpers, no kernel NFS mount required.
#[allow(dead_code)]
#[path = "../support/rig.rs"]
mod rig;
use layerfs_daemon::workspace::{
    ExportServing, ExportServingConfig, Failure, Helper, Mounter, HELPER_WAIT,
};
use layerfs_history::WorkspaceId;
use layerfs_protocol::daemon::{
    AbortDisposition, DetachDisposition, ForcedCleanup, MountPhase, Reply, Request, TeardownStage,
    UnmountControl,
};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{mpsc, Arc},
    time::{Duration, Instant},
};

fn base(label: &str) -> PathBuf {
    let root = std::env::var_os("H07_TEST_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    root.join(format!("helper-{}-{label}", std::process::id()))
}
fn run_case(label: &str, helper: Helper, before: impl FnOnce()) -> (String, MountPhase) {
    run_case_within(label, helper, HELPER_WAIT, before)
}
/// [`run_case`] with a helper deadline of `wait` in place of [`HELPER_WAIT`].
fn run_case_within(
    label: &str,
    helper: Helper,
    wait: Duration,
    before: impl FnOnce(),
) -> (String, MountPhase) {
    let base = base(label);
    fs::create_dir_all(base.join("src")).unwrap();
    fs::create_dir_all(base.join("mounts")).unwrap();
    fs::write(base.join("src/file"), b"fixture").unwrap();
    let rig = rig::Rig::new(
        &base.join("src"),
        &base.join("work"),
        Duration::from_secs(5),
    );
    let mut config = ExportServingConfig::new(
        base.join("mounts"),
        501,
        20,
        Mounter {
            mount: Helper::words("true").unwrap(),
            unmount: helper,
            force: Helper::words("true").unwrap(),
            flush: None,
        },
    );
    assert_eq!(config.helper_wait, HELPER_WAIT, "the default deadline");
    config.helper_wait = wait;
    let service = rig.service(Arc::new(ExportServing::start(config)));
    let token = match service
        .execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([33; 32]).unwrap(),
            branch: rig.branch,
        })
        .unwrap()
        .reply
    {
        Reply::Bound { token, .. } => token,
        other => panic!("{other:?}"),
    };
    service.execute_control(&Request::Attach(token)).unwrap();
    before();
    let reply = format!(
        "{:?}",
        service.execute_control(&Request::Unmount(UnmountControl {
            token,
            discard: true
        }))
    );
    let phase = match service.execute_control(&Request::Status(token)) {
        Ok(done) => match done.reply {
            Reply::Status(status) => status.kernel.unwrap().phase,
            other => panic!("{other:?}"),
        },
        Err(_) => MountPhase::Unattached,
    };
    if phase == MountPhase::Retained {
        let repeated = format!(
            "{:?}",
            service.execute_control(&Request::Unmount(UnmountControl {
                token,
                discard: true
            }))
        );
        assert_eq!(
            reply, repeated,
            "retained request must not launch another helper"
        );
    }
    // No actual kernel mount exists in this fixture. Service owns retained
    // export custody until drop.
    drop(service);
    drop(rig);
    fs::remove_dir_all(base).unwrap();
    (reply, phase)
}
#[test]
fn exited_helper_does_not_wait_for_a_descendants_pipe_eof() {
    let root = base("pipe-holder");
    fs::create_dir_all(&root).unwrap();
    let pidfile = root.join("descendant.pid");
    let script = format!("sleep 20 & echo $! > {}; exit 0", pidfile.display());
    let (send, receive) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let result = run_case(
            "pipes",
            Helper(vec!["sh".into(), "-c".into(), script]),
            || {},
        );
        let _ = send.send(result);
    });
    let result = receive.recv_timeout(Duration::from_secs(3));
    // Always release the descendant, including on failure, before asserting.
    if let Ok(pid) = fs::read_to_string(&pidfile) {
        let _ = Command::new("kill").args(["-KILL", pid.trim()]).status();
    }
    worker.join().unwrap();
    fs::remove_dir_all(root).unwrap();
    let (reply, _) = result.expect("exited helper blocked on descendant's open pipe");
    assert!(reply.contains("Unmounted"), "{reply}");
}
#[test]
fn timed_out_helper_returns_retained_and_does_not_replay() {
    // STOP makes the helper ignore TERM; KILL must reap it without wait().
    // A normal process cannot ignore SIGKILL: this tests the actual deadline,
    // not the kernel's uninterruptible U state. The deadline is 300 ms here;
    // the reply names the one that was set.
    let (reply, phase) = run_case_within(
        "timeout",
        Helper(vec!["sh".into(), "-c".into(), "kill -STOP $$".into()]),
        Duration::from_millis(300),
        || {},
    );
    assert!(
        reply.contains("Retained") && reply.contains("300ms"),
        "{reply}"
    );
    assert_eq!(phase, MountPhase::Retained);
    assert_eq!(HELPER_WAIT, Duration::from_secs(60));
}

#[test]
fn verbose_helper_preserves_busy_refusal_without_pipe_deadlock() {
    let (reply, phase) = run_case(
        "verbose",
        Helper(vec!["sh".into(), "-c".into(), "echo busy >&2; i=0; while [ $i -lt 5000 ]; do echo verbose-helper-output; i=$((i+1)); done; exit 32".into()]),
        || {},
    );
    assert!(reply.to_ascii_lowercase().contains("busy"), "{reply}");
    assert_eq!(phase, MountPhase::Ready);
}

/// A busy answer keeps what the operating system said and drops the advice
/// macOS `umount` ends it with (`diskutil unmount`), which would unmount
/// around the daemon; any other ` -- try ` text stays. The Workspace stays
/// Ready.
#[test]
fn busy_refusal_keeps_the_os_words_without_the_helpers_advice() {
    let (reply, phase) = run_case(
        "advice",
        Helper(vec![
            "sh".into(),
            "-c".into(),
            "echo \"umount({dir}): Resource busy -- try 'diskutil unmount'\" >&2; \
             echo \"note -- try this stays\" >&2; exit 1"
                .into(),
        ]),
        || {},
    );
    assert!(
        reply.contains("Busy")
            && reply.contains("unmount:kernel")
            && reply.contains("): Resource busy\\nnote -- try this stays"),
        "{reply}"
    );
    assert!(!reply.contains("diskutil"), "{reply}");
    assert_eq!(phase, MountPhase::Ready);
}

/// A plain client unmount the kernel refused (macOS `umount`'s
/// `unmount(<path>): Operation not permitted`; a System Policy refusal,
/// #1243) keeps `Retained(Detach)` and what the helper printed, and says
/// where the refusal's cause is logged. Another failure gets no such words.
#[test]
fn a_kernel_refused_unmount_says_where_its_cause_is_logged() {
    let refused = |label: &str, words: &str| {
        run_case(
            label,
            Helper(vec![
                "sh".into(),
                "-c".into(),
                format!("echo \"umount: unmount({{dir}}): {words}\" >&2; exit 1"),
            ]),
            || {},
        )
    };
    let (reply, phase) = refused("eperm", "Operation not permitted");
    assert_eq!(phase, MountPhase::Retained);
    assert!(
        reply.contains(
            "): Operation not permitted; a macOS policy that refused it is named in the kernel log"
        ) && reply.contains("file-unmount")
            && reply.contains("judges this helper as the app that started the daemon"),
        "{reply}"
    );
    let (reply, phase) = refused("eacces", "Permission denied");
    assert_eq!(phase, MountPhase::Retained);
    assert!(
        reply.contains("): Permission denied") && !reply.contains("System Policy"),
        "{reply}"
    );
}

fn wait_reaped(serving: &ExportServing, pid: u32, limit: Duration) -> String {
    let deadline = Instant::now() + limit;
    loop {
        if let Some((_, status)) = serving
            .reaped_helpers()
            .into_iter()
            .find(|(p, _)| *p == pid)
        {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "timed-out helper {pid} was not reaped within {limit:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn assert_not_zombie(pid: u32) {
    let out = Command::new("ps")
        .args(["-o", "state=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let state = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    assert!(
        !state.starts_with('Z'),
        "helper pid {pid} remained a zombie: state={state:?}"
    );
}

#[test]
fn timed_out_helper_when_mount_remains_stays_retained_reaps_zombie_and_forces_cleanly() {
    let (send, receive) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let base = base("mount-remains");
        drop(fs::remove_dir_all(&base));
        fs::create_dir_all(base.join("src")).unwrap();
        fs::create_dir_all(base.join("mounts")).unwrap();
        fs::write(base.join("src/file"), b"fixture").unwrap();
        let table = base.join("mount.table");
        let pidfile = base.join("unmount.pid");
        let rig = rig::Rig::new(
            &base.join("src"),
            &base.join("work"),
            Duration::from_secs(5),
        );
        let mut config = ExportServingConfig::new(
            base.join("mounts"),
            501,
            20,
            Mounter {
                mount: Helper(vec![
                    "sh".into(),
                    "-c".into(),
                    format!("echo '{{dir}}' > {}", table.display()),
                ]),
                unmount: Helper(vec![
                    "sh".into(),
                    "-c".into(),
                    format!("echo $$ > {}; sleep 5", pidfile.display()),
                ]),
                force: Helper(vec![
                    "sh".into(),
                    "-c".into(),
                    format!("rm -f {}", table.display()),
                ]),
                flush: None,
            },
        );
        config.helper_wait = Duration::from_millis(100);
        config.reap_wait = Duration::ZERO;
        config.mount_table = Some(table.clone());
        let export = Arc::new(ExportServing::start(config));
        let service = rig.service(export.clone());
        let token = match service
            .execute_control(&Request::Mount {
                workspace: WorkspaceId::from_authority([34; 32]).unwrap(),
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

        // Mount remains in table when unmount helper times out: keep Retained(Detach).
        let err = service
            .execute_control(&Request::Unmount(UnmountControl {
                token,
                discard: true,
            }))
            .unwrap_err();
        match &err {
            Failure::Retained(custody) => {
                assert_eq!(custody.stage, TeardownStage::Detach);
                assert!(!custody.detached);
                let work = custody.work.expect("mount work");
                assert_eq!(work.loops_entered, 1);
                assert_eq!(work.loops_exited, 0);
                assert_eq!(work.loops_joined, 0);
            }
            other => panic!("expected Retained, got {other:?}"),
        }

        // With no new Helpers::run call, background reaper reaps the child and records exit.
        let pid: u32 = fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let status = wait_reaped(&export, pid, Duration::from_secs(2));
        assert!(
            !status.is_empty(),
            "recorded exit status should not be empty"
        );
        assert_not_zombie(pid);

        // Explicit ForceUnmount on ExportKept(Detach) finishes teardown and closes Workspace.
        match service
            .execute_control(&Request::ForceUnmount {
                token,
                relinquish_unknown: false,
            })
            .unwrap()
            .reply
        {
            Reply::ForceUnmounted(done) => {
                assert_eq!(done.outcome.facts.detach, DetachDisposition::Detached);
                assert_eq!(done.outcome.work.loops_entered, 1);
                assert_eq!(done.outcome.work.loops_exited, 1);
                assert_eq!(done.outcome.work.loops_joined, 1);
                assert!(matches!(
                    done.outcome.cleanup,
                    ForcedCleanup::Queued | ForcedCleanup::Gone
                ));
            }
            other => panic!("expected ForceUnmounted, got {other:?}"),
        }
        let released = service.export_released(token).expect("export released");
        assert_eq!(released.retained, 0);
        assert!(!Path::new(&ready.directory).exists());
        assert!(service.execute_control(&Request::Status(token)).is_err());

        drop(service);
        drop(rig);
        fs::remove_dir_all(base).unwrap();
        let _ = send.send(());
    });
    receive
        .recv_timeout(Duration::from_secs(10))
        .expect("bounded test timed out");
    worker.join().unwrap();
}

#[test]
fn timed_out_helper_when_mount_already_gone_completes_teardown() {
    let (send, receive) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let base = base("mount-gone");
        drop(fs::remove_dir_all(&base));
        fs::create_dir_all(base.join("src")).unwrap();
        fs::create_dir_all(base.join("mounts")).unwrap();
        fs::write(base.join("src/file"), b"fixture").unwrap();
        let table = base.join("mount.table");
        let pidfile = base.join("unmount.pid");
        let rig = rig::Rig::new(
            &base.join("src"),
            &base.join("work"),
            Duration::from_secs(5),
        );
        let mut config = ExportServingConfig::new(
            base.join("mounts"),
            501,
            20,
            Mounter {
                mount: Helper(vec![
                    "sh".into(),
                    "-c".into(),
                    format!("echo '{{dir}}' > {}", table.display()),
                ]),
                unmount: Helper(vec![
                    "sh".into(),
                    "-c".into(),
                    format!(
                        "rm -f {}; echo $$ > {}; sleep 5",
                        table.display(),
                        pidfile.display()
                    ),
                ]),
                force: Helper::words("true").unwrap(),
                flush: None,
            },
        );
        config.helper_wait = Duration::from_millis(100);
        // The KILL ends the helper within the window: its exit is observed,
        // so no unmount of its own is still in progress.
        config.reap_wait = Duration::from_secs(2);
        config.mount_table = Some(table);
        let export = Arc::new(ExportServing::start(config));
        let service = rig.service(export.clone());
        let token = match service
            .execute_control(&Request::Mount {
                workspace: WorkspaceId::from_authority([35; 32]).unwrap(),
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

        // Helper timed out and ended, and the mount table confirms the mount
        // is gone: teardown completes.
        let reply = service
            .execute_control(&Request::Unmount(UnmountControl {
                token,
                discard: true,
            }))
            .expect("unmount should complete teardown when mount is gone")
            .reply;
        assert_eq!(reply, Reply::Unmounted(token));
        let released = service.export_released(token).expect("export released");
        assert_eq!(released.retained, 0);
        assert!(!Path::new(&ready.directory).exists());
        assert!(service.execute_control(&Request::Status(token)).is_err());

        // The timed-out helper is still reaped in the background without becoming a zombie.
        let pid: u32 = fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let status = wait_reaped(&export, pid, Duration::from_secs(2));
        assert!(!status.is_empty());
        assert_not_zombie(pid);

        drop(service);
        drop(rig);
        fs::remove_dir_all(base).unwrap();
        let _ = send.send(());
    });
    receive
        .recv_timeout(Duration::from_secs(10))
        .expect("bounded test timed out");
    worker.join().unwrap();
}

#[test]
fn a_helper_still_running_never_proves_a_vanished_mount_gone() {
    // A plain Linux `umount` drops the table entry before the superblock's
    // shutdown, which flushes the client's writes through the export. While
    // the killed helper's exit is not observed, the vanished entry is no
    // proof: the export is kept at Detach, and Force finishes it.
    let (send, receive) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let base = base("helper-running");
        drop(fs::remove_dir_all(&base));
        fs::create_dir_all(base.join("src")).unwrap();
        fs::create_dir_all(base.join("mounts")).unwrap();
        fs::write(base.join("src/file"), b"fixture").unwrap();
        let table = base.join("mount.table");
        let rig = rig::Rig::new(
            &base.join("src"),
            &base.join("work"),
            Duration::from_secs(5),
        );
        let mut config = ExportServingConfig::new(
            base.join("mounts"),
            501,
            20,
            Mounter {
                mount: Helper(vec![
                    "sh".into(),
                    "-c".into(),
                    format!("echo '{{dir}}' > {}", table.display()),
                ]),
                unmount: Helper(vec![
                    "sh".into(),
                    "-c".into(),
                    format!("rm -f {}; sleep 5", table.display()),
                ]),
                force: Helper::words("true").unwrap(),
                flush: None,
            },
        );
        config.helper_wait = Duration::from_millis(100);
        config.reap_wait = Duration::ZERO;
        config.mount_table = Some(table);
        let service = rig.service(Arc::new(ExportServing::start(config)));
        let token = match service
            .execute_control(&Request::Mount {
                workspace: WorkspaceId::from_authority([39; 32]).unwrap(),
                branch: rig.branch,
            })
            .unwrap()
            .reply
        {
            Reply::Bound { token, .. } => token,
            other => panic!("{other:?}"),
        };
        service.execute_control(&Request::Attach(token)).unwrap();
        match service
            .execute_control(&Request::Unmount(UnmountControl {
                token,
                discard: true,
            }))
            .unwrap_err()
        {
            Failure::Retained(custody) => {
                assert_eq!(custody.stage, TeardownStage::Detach);
                assert!(!custody.detached);
            }
            other => panic!("expected Retained, got {other:?}"),
        }
        match service
            .execute_control(&Request::ForceUnmount {
                token,
                relinquish_unknown: false,
            })
            .unwrap()
            .reply
        {
            Reply::ForceUnmounted(done) => {
                assert_eq!(done.outcome.facts.detach, DetachDisposition::Detached);
            }
            other => panic!("expected ForceUnmounted, got {other:?}"),
        }
        drop(service);
        drop(rig);
        fs::remove_dir_all(base).unwrap();
        let _ = send.send(());
    });
    receive
        .recv_timeout(Duration::from_secs(10))
        .expect("bounded test timed out");
    worker.join().unwrap();
}

#[test]
fn a_lazily_detached_force_helper_never_completes_teardown() {
    // `umount -f -l` detaches lazily: the mount leaves the host's table while
    // the kernel still holds its superblock. A vanished entry is therefore no
    // proof that the client's mount ended, and Force must keep the custody.
    let (send, receive) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let base = base("lazy-force");
        drop(fs::remove_dir_all(&base));
        fs::create_dir_all(base.join("src")).unwrap();
        fs::create_dir_all(base.join("mounts")).unwrap();
        fs::write(base.join("src/file"), b"fixture").unwrap();
        let table = base.join("mount.table");
        let rig = rig::Rig::new(
            &base.join("src"),
            &base.join("work"),
            Duration::from_secs(5),
        );
        let mut config = ExportServingConfig::new(
            base.join("mounts"),
            501,
            20,
            Mounter {
                mount: Helper(vec![
                    "sh".into(),
                    "-c".into(),
                    format!("echo '{{dir}}' > {}", table.display()),
                ]),
                unmount: Helper(vec!["sh".into(), "-c".into(), "exit 1".into()]),
                // `-l` is what the Linux force helper (`umount -f -l`) passes:
                // the helper fails, yet the entry is gone from the table.
                force: Helper(vec![
                    "sh".into(),
                    "-c".into(),
                    format!("rm -f {}; exit 1", table.display()),
                    "-l".into(),
                ]),
                flush: None,
            },
        );
        config.mount_table = Some(table.clone());
        let export = Arc::new(ExportServing::start(config));
        let service = rig.service(export);
        let token = match service
            .execute_control(&Request::Mount {
                workspace: WorkspaceId::from_authority([38; 32]).unwrap(),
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

        // The plain helper fails while the table still lists the mount.
        let err = service
            .execute_control(&Request::Unmount(UnmountControl {
                token,
                discard: true,
            }))
            .unwrap_err();
        match &err {
            Failure::Retained(custody) => {
                assert_eq!(custody.stage, TeardownStage::Detach);
                assert!(!custody.detached);
            }
            other => panic!("expected Retained, got {other:?}"),
        }

        // The forced helper fails too, and the entry is gone from the table:
        // a lazy detach, so the mount is not known gone.
        let err = service
            .execute_control(&Request::ForceUnmount {
                token,
                relinquish_unknown: false,
            })
            .unwrap_err();
        match &err {
            Failure::Retained(custody) => {
                assert_eq!(custody.stage, TeardownStage::Detach);
                assert!(!custody.detached);
                assert_eq!(
                    custody.forced.as_ref().map(|facts| facts.detach),
                    Some(DetachDisposition::Failed)
                );
            }
            other => panic!("expected Retained, got {other:?}"),
        }
        assert!(Path::new(&ready.directory).exists());
        match service.execute_control(&Request::Status(token)) {
            Ok(done) => match done.reply {
                Reply::Status(status) => assert_eq!(
                    status.kernel.map(|kernel| kernel.phase),
                    Some(MountPhase::Retained)
                ),
                other => panic!("{other:?}"),
            },
            Err(error) => panic!("{error:?}"),
        }
        assert!(
            service.retained_export(token).unwrap().is_some(),
            "the export stays in custody"
        );
        assert!(service.export_released(token).is_none());
        assert!(!table.exists(), "the lazy helper removed the table entry");

        drop(service);
        drop(rig);
        fs::remove_dir_all(base).unwrap();
        let _ = send.send(());
    });
    receive
        .recv_timeout(Duration::from_secs(10))
        .expect("bounded test timed out");
    worker.join().unwrap();
}

#[test]
fn canonical_mount_paths_and_unreadable_table_preserve_detach_safety() {
    let (send, receive) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let base = base("canon-table");
        drop(fs::remove_dir_all(&base));
        fs::create_dir_all(base.join("src")).unwrap();
        fs::create_dir_all(base.join("real_mounts")).unwrap();
        let link_mounts = base.join("link_mounts");
        std::os::unix::fs::symlink(base.join("real_mounts"), &link_mounts).unwrap();
        fs::write(base.join("src/file"), b"fixture").unwrap();
        let table = base.join("mount.table");
        let rig = rig::Rig::new(
            &base.join("src"),
            &base.join("work"),
            Duration::from_secs(5),
        );
        let mut config = ExportServingConfig::new(
            link_mounts,
            501,
            20,
            Mounter {
                // Record the canonicalized path (like macOS /sbin/mount printing /private/...).
                mount: Helper(vec![
                    "sh".into(),
                    "-c".into(),
                    format!("cd '{{dir}}' && pwd -P > {}", table.display()),
                ]),
                unmount: Helper(vec!["sh".into(), "-c".into(), "exit 1".into()]),
                force: Helper(vec!["sh".into(), "-c".into(), "exit 1".into()]),
                flush: None,
            },
        );
        config.mount_table = Some(table.clone());
        let export = Arc::new(ExportServing::start(config));
        let service = rig.service(export);
        let token = match service
            .execute_control(&Request::Mount {
                workspace: WorkspaceId::from_authority([36; 32]).unwrap(),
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

        // M1: Replace mount.table with a directory so reading fails with a non-NotFound error.
        // Unmount must NOT treat the read error as an empty mount table; it must keep Retained.
        fs::remove_file(&table).unwrap();
        fs::create_dir(&table).unwrap();
        let err = service
            .execute_control(&Request::Unmount(UnmountControl {
                token,
                discard: true,
            }))
            .unwrap_err();
        assert!(
            matches!(err, Failure::Retained(_)),
            "expected Retained, got {err:?}"
        );
        assert!(Path::new(&ready.directory).exists());

        // M2: Once mount.table is removed (NotFound -> mount gone), even if force helper exits 1
        // ("not currently mounted"), canonicalized tracked path recognizes the mount is gone.
        fs::remove_dir(&table).unwrap();
        match service
            .execute_control(&Request::ForceUnmount {
                token,
                relinquish_unknown: false,
            })
            .unwrap()
            .reply
        {
            Reply::ForceUnmounted(done) => {
                assert_eq!(done.outcome.facts.detach, DetachDisposition::Detached);
                assert_eq!(done.outcome.work.loops_joined, 1);
            }
            other => panic!("expected ForceUnmounted, got {other:?}"),
        }
        assert!(!Path::new(&ready.directory).exists());

        drop(service);
        drop(rig);
        fs::remove_dir_all(base).unwrap();
        let _ = send.send(());
    });
    receive
        .recv_timeout(Duration::from_secs(10))
        .expect("bounded test timed out");
    worker.join().unwrap();
}

/// The mount home is a symbolic link (macOS `/var`, `/tmp` are
/// `/private/...`), so the host's table prints the resolved point. A still
/// mounted Workspace must stay `Retained(Detach)` even when the mount
/// directory itself cannot be resolved: that lookup would go through the
/// mount, which is exactly what a wedged client makes fail.
#[test]
fn a_listed_canonical_mount_stays_retained_when_the_mount_point_does_not_resolve() {
    let (send, receive) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let base = base("canon-listed");
        drop(fs::remove_dir_all(&base));
        fs::create_dir_all(base.join("src")).unwrap();
        fs::create_dir_all(base.join("real_mounts")).unwrap();
        let link_mounts = base.join("link_mounts");
        std::os::unix::fs::symlink(base.join("real_mounts"), &link_mounts).unwrap();
        fs::write(base.join("src/file"), b"fixture").unwrap();
        let table = base.join("mount.table");
        let rig = rig::Rig::new(
            &base.join("src"),
            &base.join("work"),
            Duration::from_secs(5),
        );
        let mut config = ExportServingConfig::new(
            link_mounts,
            501,
            20,
            Mounter {
                // The host prints the resolved path, as `mount` does on macOS.
                mount: Helper(vec![
                    "sh".into(),
                    "-c".into(),
                    format!("cd '{{dir}}' && pwd -P > {}", table.display()),
                ]),
                unmount: Helper(vec!["sh".into(), "-c".into(), "exit 1".into()]),
                force: Helper::words("true").unwrap(),
                flush: None,
            },
        );
        config.mount_table = Some(table.clone());
        let export = Arc::new(ExportServing::start(config));
        let service = rig.service(export);
        let token = match service
            .execute_control(&Request::Mount {
                workspace: WorkspaceId::from_authority([37; 32]).unwrap(),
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
        let name = ready.directory.rsplit('/').next().unwrap().to_owned();
        let canonical = base.canonicalize().unwrap().join("real_mounts").join(&name);
        let listed = || fs::read_to_string(&table).unwrap().trim().to_owned();
        assert_eq!(
            listed(),
            canonical.display().to_string(),
            "the table lists the resolved point, never the configured home"
        );

        // The mount point stops resolving (a wedged mount answers EIO here).
        fs::remove_dir(&ready.directory).unwrap();
        std::os::unix::fs::symlink(base.join("gone"), &ready.directory).unwrap();

        // The table still lists it, so the mount is not gone: keep custody.
        let err = service
            .execute_control(&Request::Unmount(UnmountControl {
                token,
                discard: true,
            }))
            .unwrap_err();
        match &err {
            Failure::Retained(custody) => {
                assert_eq!(custody.stage, TeardownStage::Detach);
                assert!(!custody.detached);
            }
            other => panic!("expected Retained, got {other:?}"),
        }
        assert_eq!(
            listed(),
            canonical.display().to_string(),
            "an unresolved mount point must not be read as a removed mount"
        );

        drop(service);
        drop(rig);
        fs::remove_dir_all(base).unwrap();
        let _ = send.send(());
    });
    receive
        .recv_timeout(Duration::from_secs(10))
        .expect("bounded test timed out");
    worker.join().unwrap();
}

/// Mounts and attaches one Workspace on `service`, answering its token and
/// mount directory.
fn attached(
    service: &layerfs_daemon::workspace::Service,
    branch: layerfs_history::BranchId,
    seed: u8,
) -> (layerfs_protocol::daemon::WorkspaceToken, String) {
    let token = match service
        .execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([seed; 32]).unwrap(),
            branch,
        })
        .unwrap()
        .reply
    {
        Reply::Bound { token, .. } => token,
        other => panic!("{other:?}"),
    };
    match service
        .execute_control(&Request::Attach(token))
        .unwrap()
        .reply
    {
        Reply::Ready(ready) => (token, ready.directory),
        other => panic!("{other:?}"),
    }
}

fn force(
    service: &layerfs_daemon::workspace::Service,
    token: layerfs_protocol::daemon::WorkspaceToken,
) -> Result<Reply, Failure> {
    service
        .execute_control(&Request::ForceUnmount {
            token,
            relinquish_unknown: false,
        })
        .map(|done| done.reply)
}

fn runs(count: &Path) -> usize {
    fs::read_to_string(count).map_or(0, |text| text.lines().count())
}

/// An exit status of zero alone must never release the only export.
#[test]
fn successful_helpers_need_mount_table_confirmation() {
    let base = base("zero-exit");
    drop(fs::remove_dir_all(&base));
    fs::create_dir_all(base.join("src")).unwrap();
    fs::create_dir_all(base.join("mounts")).unwrap();
    fs::write(base.join("src/file"), b"fixture").unwrap();
    let table = base.join("mount.table");
    let rig = rig::Rig::new(
        &base.join("src"),
        &base.join("work"),
        Duration::from_secs(5),
    );
    let mut config = ExportServingConfig::new(
        base.join("mounts"),
        501,
        20,
        Mounter {
            mount: Helper(vec![
                "sh".into(),
                "-c".into(),
                "echo \"$1\" > \"$2\"".into(),
                "mount".into(),
                "{dir}".into(),
                table.display().to_string(),
            ]),
            unmount: Helper::words("true").unwrap(),
            force: Helper::words("true").unwrap(),
            flush: None,
        },
    );
    config.mount_table = Some(table.clone());
    let service = rig.service(Arc::new(ExportServing::start(config)));
    let (token, directory) = attached(&service, rig.branch, 44);
    assert_eq!(fs::read_to_string(&table).unwrap().trim(), directory);

    // Neither ordinary nor forced teardown may close a still-listed export.
    let refused = service
        .execute_control(&Request::Unmount(UnmountControl {
            token,
            discard: true,
        }))
        .unwrap_err();
    assert!(matches!(refused, Failure::Retained(ref kept)
        if !kept.detached && kept.stage == TeardownStage::Detach && kept.forced.is_none()));
    assert!(
        matches!(force(&service, token), Err(Failure::Retained(ref kept))
        if !kept.detached && kept.force_admitted && kept.detail.contains("still mounted"))
    );
    assert_eq!(service.workspaces(), Some(1));
    assert!(Path::new(&directory).is_dir());

    // An explicit retry can complete once the table confirms removal.
    fs::write(&table, b"").unwrap();
    assert!(matches!(
        force(&service, token),
        Ok(Reply::ForceUnmounted(_))
    ));
    assert!(!Path::new(&directory).exists());
    assert_eq!(service.workspaces(), Some(0));

    // A table read error after a zero exit leaves the original export held.
    let (token, directory) = attached(&service, rig.branch, 45);
    fs::remove_file(&table).unwrap();
    fs::create_dir(&table).unwrap();
    assert!(
        matches!(force(&service, token), Err(Failure::Retained(ref kept))
        if !kept.detached && !kept.force_admitted && kept.detail.contains("cannot verify detach"))
    );
    assert_eq!(service.workspaces(), Some(1));
    assert!(Path::new(&directory).is_dir());
    drop(service);
    drop(rig);
    fs::remove_dir_all(base).unwrap();
}

/// A forced client unmount that fails without `busy` while the host still
/// lists the mount (macOS `umount -f` that cannot reach the mount point,
/// #1230) keeps `Retained(Detach)` with `detach: Failed` and what the helper
/// printed. That helper ended, so the next explicit force asks for the
/// detach again, once, and finishes the teardown when it succeeds.
#[test]
fn a_forced_detach_that_failed_is_asked_again_by_the_next_force() {
    let (send, receive) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let base = base("force-failed");
        drop(fs::remove_dir_all(&base));
        fs::create_dir_all(base.join("src")).unwrap();
        fs::create_dir_all(base.join("mounts")).unwrap();
        fs::write(base.join("src/file"), b"fixture").unwrap();
        let table = base.join("mount.table");
        let blocked = base.join("blocked");
        let count = base.join("force.count");
        fs::write(&blocked, b"").unwrap();
        let refused = "echo 'umount: unmount({dir}): Permission denied' >&2; exit 1";
        let rig = rig::Rig::new(
            &base.join("src"),
            &base.join("work"),
            Duration::from_secs(5),
        );
        let mut config = ExportServingConfig::new(
            base.join("mounts"),
            501,
            20,
            Mounter {
                mount: Helper(vec![
                    "sh".into(),
                    "-c".into(),
                    format!("echo '{{dir}}' > {}", table.display()),
                ]),
                unmount: Helper(vec!["sh".into(), "-c".into(), refused.into()]),
                force: Helper(vec![
                    "sh".into(),
                    "-c".into(),
                    format!(
                        "echo x >> {}; if [ -e {} ]; then {refused}; fi; rm -f {}",
                        count.display(),
                        blocked.display(),
                        table.display()
                    ),
                ]),
                flush: None,
            },
        );
        config.mount_table = Some(table.clone());
        let service = rig.service(Arc::new(ExportServing::start(config)));
        let (token, directory) = attached(&service, rig.branch, 40);

        // The plain client unmount fails without `busy`: its words are kept.
        match service
            .execute_control(&Request::Unmount(UnmountControl {
                token,
                discard: true,
            }))
            .unwrap_err()
        {
            Failure::Retained(custody) => {
                assert_eq!(custody.stage, TeardownStage::Detach);
                assert!(custody.forced.is_none());
                assert!(custody.force_admitted, "{custody:?}");
                assert!(custody.detail.contains("Permission denied"), "{custody:?}");
            }
            other => panic!("expected Retained, got {other:?}"),
        }

        // The one forced client unmount fails the same way.
        match force(&service, token).unwrap_err() {
            Failure::Retained(custody) => {
                assert_eq!(custody.stage, TeardownStage::Detach);
                let facts = custody.forced.as_ref().expect("forced facts");
                assert_eq!(facts.abort, AbortDisposition::Written);
                assert_eq!(facts.detach, DetachDisposition::Failed);
                assert!(custody.force_admitted, "{custody:?}");
                assert!(custody.detail.contains("Permission denied"), "{custody:?}");
            }
            other => panic!("expected Retained, got {other:?}"),
        }
        assert_eq!(runs(&count), 1);

        // Its cause gone, the next force asks for the detach once more.
        fs::remove_file(&blocked).unwrap();
        match force(&service, token).unwrap() {
            Reply::ForceUnmounted(done) => {
                assert_eq!(done.outcome.facts.detach, DetachDisposition::Detached);
            }
            other => panic!("expected ForceUnmounted, got {other:?}"),
        }
        assert_eq!(runs(&count), 2);
        assert!(!Path::new(&directory).exists());
        assert!(service.execute_control(&Request::Status(token)).is_err());

        drop(service);
        drop(rig);
        fs::remove_dir_all(base).unwrap();
        let _ = send.send(());
    });
    receive
        .recv_timeout(Duration::from_secs(10))
        .expect("bounded test timed out");
    worker.join().unwrap();
}

/// A forced client unmount killed at its deadline may still be inside the
/// kernel's unmount, itself or through a child it started, whether or not
/// its own exit was then observed: its custody is kept, and a later force
/// never runs a second helper over it (#1230).
#[test]
fn a_forced_detach_still_running_is_never_asked_again() {
    killed_force_helper("force-running", 41, Kill::Running);
}

#[test]
fn a_forced_detach_killed_and_reaped_is_never_asked_again() {
    killed_force_helper("force-reaped", 42, Kill::Reaped);
}

/// A forced client unmount that another process ended by a signal gave no
/// exit status of its own, and a child it started may outlive it: kept the
/// same way, never asked again (#1242).
#[test]
fn a_forced_detach_ended_by_a_signal_is_never_asked_again() {
    killed_force_helper("force-signaled", 43, Kill::Signaled);
}

/// How the forced client unmount ends.
#[derive(Clone, Copy, Debug)]
enum Kill {
    /// Killed at its deadline; its exit is not waited for.
    Running,
    /// Killed at its deadline; its exit is waited for and recorded.
    Reaped,
    /// Ended by a signal before its deadline, with no exit status.
    Signaled,
}

fn killed_force_helper(label: &'static str, seed: u8, kill: Kill) {
    let (send, receive) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let base = base(label);
        drop(fs::remove_dir_all(&base));
        fs::create_dir_all(base.join("src")).unwrap();
        fs::create_dir_all(base.join("mounts")).unwrap();
        fs::write(base.join("src/file"), b"fixture").unwrap();
        let table = base.join("mount.table");
        let count = base.join("force.count");
        let pidfile = base.join("force.pid");
        let rig = rig::Rig::new(
            &base.join("src"),
            &base.join("work"),
            Duration::from_secs(5),
        );
        let ending = match kill {
            Kill::Running | Kill::Reaped => "sleep 5",
            Kill::Signaled => "kill -KILL $$",
        };
        let mut config = ExportServingConfig::new(
            base.join("mounts"),
            501,
            20,
            Mounter {
                mount: Helper(vec![
                    "sh".into(),
                    "-c".into(),
                    format!("echo '{{dir}}' > {}", table.display()),
                ]),
                unmount: Helper(vec!["sh".into(), "-c".into(), "exit 1".into()]),
                force: Helper(vec![
                    "sh".into(),
                    "-c".into(),
                    format!(
                        "echo $$ > {}; echo x >> {}; {ending}",
                        pidfile.display(),
                        count.display()
                    ),
                ]),
                flush: None,
            },
        );
        (config.helper_wait, config.reap_wait) = match kill {
            Kill::Running => (Duration::from_millis(100), Duration::ZERO),
            Kill::Reaped => (Duration::from_millis(100), Duration::from_secs(5)),
            Kill::Signaled => (Duration::from_secs(5), Duration::ZERO),
        };
        config.mount_table = Some(table.clone());
        let export = Arc::new(ExportServing::start(config));
        let service = rig.service(export.clone());
        let (token, _) = attached(&service, rig.branch, seed);
        assert!(matches!(
            service.execute_control(&Request::Unmount(UnmountControl {
                token,
                discard: true,
            })),
            Err(Failure::Retained(_))
        ));
        let first = match force(&service, token).unwrap_err() {
            Failure::Retained(custody) => {
                let facts = custody.forced.clone().expect("forced facts");
                assert_eq!(facts.detach, DetachDisposition::Failed);
                assert!(!custody.force_admitted, "{kill:?}: {custody:?}");
                let pid: u32 = fs::read_to_string(&pidfile)
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap();
                let reaped = || export.reaped_helpers().iter().any(|(p, _)| *p == pid);
                let said = |words: &str| custody.detail.contains(words);
                match kill {
                    Kill::Running => {
                        assert!(said("exit not observed"), "{custody:?}");
                        assert!(!said("exit reaped"), "{custody:?}");
                    }
                    Kill::Reaped => {
                        assert!(said("exit reaped"), "{custody:?}");
                        assert!(reaped(), "helper {pid} recorded as reaped");
                    }
                    Kill::Signaled => {
                        assert!(said("signal"), "{custody:?}");
                        assert!(!said("did not finish"), "{custody:?}");
                    }
                }
                format!("{custody:?}")
            }
            other => panic!("expected Retained, got {other:?}"),
        };
        match force(&service, token).unwrap_err() {
            Failure::Retained(custody) => assert_eq!(format!("{custody:?}"), first),
            other => panic!("expected Retained, got {other:?}"),
        }
        assert_eq!(runs(&count), 1, "no second helper over a running one");

        drop(service);
        drop(rig);
        fs::remove_dir_all(base).unwrap();
        let _ = send.send(());
    });
    receive
        .recv_timeout(Duration::from_secs(10))
        .expect("bounded test timed out");
    worker.join().unwrap();
}
