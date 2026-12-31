//! Real control Service with process helpers, no kernel NFS mount required.
#[allow(dead_code)]
#[path = "../support/rig.rs"]
mod rig;
use layerfs_daemon::workspace::{
    ExportServing, ExportServingConfig, Failure, Helper, Mounter, HELPER_WAIT,
};
use layerfs_history::WorkspaceId;
use layerfs_protocol::daemon::{ControlCode, ForcedCleanup, Reply, Request};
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
fn run_case(label: &str, helper: Helper, before: impl FnOnce()) -> (String, bool) {
    run_case_within(label, helper, HELPER_WAIT, before)
}
/// [`run_case`] with a helper deadline of `wait` in place of [`HELPER_WAIT`].
fn run_case_within(
    label: &str,
    helper: Helper,
    wait: Duration,
    before: impl FnOnce(),
) -> (String, bool) {
    let mounter = Mounter {
        mount: Helper::words("true").unwrap(),
        force: helper,
        flush: None,
    };
    with_service(label, mounter, wait, |service, branch| {
        let token = match service
            .execute_control(&Request::Mount {
                workspace: WorkspaceId::from_authority([33; 32]).unwrap(),
                target: layerfs_protocol::daemon::BindTarget::Id(branch),
                place: layerfs_protocol::daemon::MountPlace::default(),
                options: layerfs_protocol::daemon::MountOptions::default(),
            })
            .unwrap()
            .reply
        {
            Reply::Mounted {
                token,
                ready: Some(_),
                ..
            } => token,
            other => panic!("{other:?}"),
        };
        before();
        let reply = format!("{:?}", force(service, token));
        let phase = match service.execute_control(&Request::Status(token)) {
            Ok(done) => match done.reply {
                Reply::Status(status) => status.kernel.unwrap().mounted,
                other => panic!("{other:?}"),
            },
            Err(_) => false,
        };
        (reply, phase)
    })
}

fn with_service<T>(
    label: &str,
    mounter: Mounter,
    wait: Duration,
    check: impl FnOnce(&layerfs_daemon::workspace::Service, layerfs_history::BranchId) -> T,
) -> T {
    let base = base(label);
    fs::create_dir_all(base.join("src")).unwrap();
    fs::create_dir_all(base.join("mounts")).unwrap();
    fs::write(base.join("src/file"), b"fixture").unwrap();
    let rig = rig::Rig::new(
        &base.join("src"),
        &base.join("work"),
        Duration::from_secs(5),
    );
    let mut config = ExportServingConfig::new(base.join("mounts"), 501, 20, mounter);
    assert_eq!(config.helper_wait, HELPER_WAIT, "the default deadline");
    config.helper_wait = wait;
    let service = rig.service(Arc::new(ExportServing::start(config)));
    let result = check(&service, rig.branch);
    // No actual kernel mount exists in this fixture. The entry keeps its
    // export until drop.
    drop(service);
    drop(rig);
    fs::remove_dir_all(base).unwrap();
    result
}

#[test]
fn timed_out_attach_never_claims_ready_or_runs_detach() {
    let label = "attach-timeout";
    let marker = base(label).join("detach");
    let mounter = Mounter {
        mount: Helper::words("sleep 20").unwrap(),
        force: Helper(vec!["touch".into(), marker.to_str().unwrap().into()]),
        flush: None,
    };
    with_service(
        label,
        mounter,
        Duration::from_millis(300),
        |service, branch| {
            let workspace = WorkspaceId::from_authority([33; 32]).unwrap();
            let error = service
                .execute_control(&Request::Mount {
                    workspace,
                    target: layerfs_protocol::daemon::BindTarget::Id(branch),
                    place: layerfs_protocol::daemon::MountPlace::default(),
                    options: layerfs_protocol::daemon::MountOptions::default(),
                })
                .unwrap_err()
                .wire();
            assert_eq!(error.code, ControlCode::Unknown);
            assert_eq!(error.phase, "attach:mount");
            let ws_hex = layerfs_protocol::sdk::hex(&workspace.to_bytes());
            let Reply::Sdk(page) = service
                .execute_control(&Request::Sdk(layerfs_protocol::sdk::SdkCall {
                    method: "sandbox.doctor_workspaces".into(),
                    args: layerfs_protocol::sdk::SdkValue::map([(
                        "workspace",
                        layerfs_protocol::sdk::SdkValue::text(&ws_hex),
                    )]),
                }))
                .unwrap()
                .reply
            else {
                panic!("expected doctor_workspaces reply");
            };
            let namespace = match page.get("workspaces") {
                Some(layerfs_protocol::sdk::SdkValue::List(items)) => {
                    items[0].get_int("namespace").unwrap()
                }
                other => panic!("expected workspaces list, got {other:?}"),
            };
            let token = layerfs_protocol::daemon::WorkspaceToken {
                workspace,
                namespace,
            };
            let Reply::Status(status) = service
                .execute_control(&Request::Status(token))
                .unwrap()
                .reply
            else {
                panic!("expected workspace status");
            };
            assert!(status.broken.is_some());
            let kernel = status.kernel.unwrap();
            assert!(!kernel.mounted);
            assert!(kernel.ready.is_none() && !kernel.detached);
            never_asked_again(&force(service, token).unwrap_err());
            assert!(!marker.exists());
            assert!(service.export_held(token).is_some());
        },
    );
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
    assert!(reply.contains("ForceUnmounted"), "{reply}");
}
/// A detach that was not established: the refusal is `unmount:still_mounted`
/// and the entry keeps its export, revoked. True when a later unmount may ask
/// the helper again (it answered `Failed` with its own exit status), false
/// when its outcome is unknown (`Unknown`: killed, ended by a signal, or a
/// detach nothing could verify).
fn still_mounted(failure: &Failure) -> bool {
    let Failure::Kernel(refusal) = failure else {
        panic!("expected unmount:still_mounted, got {failure:?}");
    };
    assert_eq!(refusal.phase, "unmount:still_mounted", "{refusal:?}");
    match refusal.code {
        ControlCode::Failed => true,
        ControlCode::Unknown => false,
        other => panic!("{other:?}: {refusal:?}"),
    }
}
/// The detail of a refusal.
fn detail(failure: &Failure) -> String {
    failure.wire().detail
}
/// A later unmount after an unknown detach is refused before any effect:
/// no second helper runs over the first.
fn never_asked_again(failure: &Failure) {
    let refusal = failure.wire();
    assert_eq!(refusal.phase, "force:admission", "{failure:?}");
    assert_eq!(refusal.code, ControlCode::Unknown, "{failure:?}");
}
#[test]
fn timed_out_helper_returns_still_mounted_unknown() {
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
        reply.contains("unmount:still_mounted")
            && reply.contains("Unknown")
            && reply.contains("300ms"),
        "{reply}"
    );
    assert!(phase);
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
    assert!(phase);
}

/// A busy answer keeps what the operating system said and drops the advice
/// macOS `umount` ends it with (`diskutil unmount`), which would unmount
/// around the daemon. The Workspace keeps the export.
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
        reply.contains("unmount:still_mounted")
            && reply.contains("forced client unmount")
            && reply.contains("): Resource busy\\nnote -- try this stays"),
        "{reply}"
    );
    assert!(!reply.contains("diskutil"), "{reply}");
    assert!(phase);
}

/// A forced client unmount the kernel refused (macOS `umount`'s
/// `unmount(<path>): Operation not permitted`; a System Policy refusal,
/// #1243) answers `unmount:still_mounted` with what the helper printed, and says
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
    assert!(phase);
    assert!(
        reply.contains(
            "): Operation not permitted; a macOS policy that refused it is named in the kernel log"
        ) && reply.contains("file-unmount")
            && reply.contains("judges this helper as the app that started the daemon"),
        "{reply}"
    );
    let (reply, phase) = refused("eacces", "Permission denied");
    assert!(phase);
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
fn timed_out_helper_when_mount_remains_stays_retained_reaps_zombie_without_replay() {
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
                force: Helper(vec![
                    "sh".into(),
                    "-c".into(),
                    format!("echo $$ > {}; sleep 5", pidfile.display()),
                ]),
                flush: None,
            },
        );
        config.helper_wait = Duration::from_millis(100);
        config.reap_wait = Duration::ZERO;
        config.mount_table = Some(table.clone());
        let export = Arc::new(ExportServing::start(config));
        let service = rig.service(export.clone());
        let (token, ready) = match service
            .execute_control(&Request::Mount {
                workspace: WorkspaceId::from_authority([34; 32]).unwrap(),
                target: layerfs_protocol::daemon::BindTarget::Id(rig.branch),
                place: layerfs_protocol::daemon::MountPlace::default(),
                options: layerfs_protocol::daemon::MountOptions::default(),
            })
            .unwrap()
            .reply
        {
            Reply::Mounted {
                token,
                ready: Some(ready),
                ..
            } => (token, *ready),
            other => panic!("{other:?}"),
        };

        // Mount remains in table when unmount helper times out: the export
        // stays, still serving (no thread stopped), its outcome unknown.
        let err = force(&service, token).unwrap_err();
        assert!(!still_mounted(&err));
        match service
            .execute_control(&Request::Status(token))
            .unwrap()
            .reply
        {
            Reply::Status(status) => {
                let kernel = status.kernel.expect("kernel block");
                assert!(kernel.mounted);
                assert!(!kernel.detached);
                let (_, exited, joined) = service.export_activity(token).unwrap();
                assert!(!exited && !joined);
            }
            other => panic!("{other:?}"),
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

        // Reaping the killed helper cannot authorize another detach.
        never_asked_again(&force(&service, token).unwrap_err());
        assert!(Path::new(&ready.directory).exists());
        assert_eq!(fs::read_to_string(pidfile).unwrap().trim(), pid.to_string());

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
                force: Helper(vec![
                    "sh".into(),
                    "-c".into(),
                    format!(
                        "rm -f {}; echo $$ > {}; sleep 5",
                        table.display(),
                        pidfile.display()
                    ),
                ]),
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
        let (token, ready) = match service
            .execute_control(&Request::Mount {
                workspace: WorkspaceId::from_authority([35; 32]).unwrap(),
                target: layerfs_protocol::daemon::BindTarget::Id(rig.branch),
                place: layerfs_protocol::daemon::MountPlace::default(),
                options: layerfs_protocol::daemon::MountOptions::default(),
            })
            .unwrap()
            .reply
        {
            Reply::Mounted {
                token,
                ready: Some(ready),
                ..
            } => (token, *ready),
            other => panic!("{other:?}"),
        };

        // Helper timed out and ended, and the mount table confirms the mount
        // is gone: teardown completes.
        match force(&service, token).unwrap() {
            Reply::ForceUnmounted(done) => {
                assert_eq!(done.token, token);
                assert!(matches!(
                    done.cleanup,
                    ForcedCleanup::Held | ForcedCleanup::Gone
                ));
            }
            other => panic!("expected ForceUnmounted, got {other:?}"),
        }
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
    // proof: the export is kept at Detach.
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
                force: Helper(vec![
                    "sh".into(),
                    "-c".into(),
                    format!("rm -f {}; sleep 5", table.display()),
                ]),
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
                target: layerfs_protocol::daemon::BindTarget::Id(rig.branch),
                place: layerfs_protocol::daemon::MountPlace::default(),
                options: layerfs_protocol::daemon::MountOptions::default(),
            })
            .unwrap()
            .reply
        {
            Reply::Mounted {
                token,
                ready: Some(_),
                ..
            } => token,
            other => panic!("{other:?}"),
        };
        assert!(!still_mounted(&force(&service, token).unwrap_err()));
        // A vanished mount does not authorize another detach.
        never_asked_again(&force(&service, token).unwrap_err());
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
        let (token, ready) = match service
            .execute_control(&Request::Mount {
                workspace: WorkspaceId::from_authority([38; 32]).unwrap(),
                target: layerfs_protocol::daemon::BindTarget::Id(rig.branch),
                place: layerfs_protocol::daemon::MountPlace::default(),
                options: layerfs_protocol::daemon::MountOptions::default(),
            })
            .unwrap()
            .reply
        {
            Reply::Mounted {
                token,
                ready: Some(ready),
                ..
            } => (token, *ready),
            other => panic!("{other:?}"),
        };

        // The forced helper fails, and the entry is gone from the table:
        // a lazy detach, so the mount is not known gone. It answered with
        // its own exit status, so a later unmount may ask again.
        let err = force(&service, token).unwrap_err();
        assert!(still_mounted(&err));
        assert!(Path::new(&ready.directory).exists());
        match service.execute_control(&Request::Status(token)) {
            Ok(done) => match done.reply {
                Reply::Status(status) => {
                    assert_eq!(status.kernel.map(|kernel| kernel.mounted), Some(true))
                }
                other => panic!("{other:?}"),
            },
            Err(error) => panic!("{error:?}"),
        }
        assert!(
            service.export_held(token).is_some(),
            "the export stays in the entry"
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
                force: Helper(vec!["sh".into(), "-c".into(), "exit 1".into()]),
                flush: None,
            },
        );
        config.mount_table = Some(table.clone());
        let export = Arc::new(ExportServing::start(config));
        let service = rig.service(export);
        let (token, ready) = match service
            .execute_control(&Request::Mount {
                workspace: WorkspaceId::from_authority([36; 32]).unwrap(),
                target: layerfs_protocol::daemon::BindTarget::Id(rig.branch),
                place: layerfs_protocol::daemon::MountPlace::default(),
                options: layerfs_protocol::daemon::MountOptions::default(),
            })
            .unwrap()
            .reply
        {
            Reply::Mounted {
                token,
                ready: Some(ready),
                ..
            } => (token, *ready),
            other => panic!("{other:?}"),
        };

        // M1: Replace mount.table with a directory so reading fails with a non-NotFound error.
        // Unmount must NOT treat the read error as an empty mount table; it
        // must keep the export.
        fs::remove_file(&table).unwrap();
        fs::create_dir(&table).unwrap();
        let err = force(&service, token).unwrap_err();
        assert!(still_mounted(&err));
        assert!(Path::new(&ready.directory).exists());

        // M2: Once mount.table is removed (NotFound -> mount gone), even if force helper exits 1
        // ("not currently mounted"), canonicalized tracked path recognizes the mount is gone.
        fs::remove_dir(&table).unwrap();
        match force(&service, token).unwrap() {
            Reply::ForceUnmounted(done) => assert_eq!(done.token, token),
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
/// mounted Workspace must keep its export even when the mount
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
                force: Helper(vec!["sh".into(), "-c".into(), "exit 1".into()]),
                flush: None,
            },
        );
        config.mount_table = Some(table.clone());
        let export = Arc::new(ExportServing::start(config));
        let service = rig.service(export);
        let (token, ready) = match service
            .execute_control(&Request::Mount {
                workspace: WorkspaceId::from_authority([37; 32]).unwrap(),
                target: layerfs_protocol::daemon::BindTarget::Id(rig.branch),
                place: layerfs_protocol::daemon::MountPlace::default(),
                options: layerfs_protocol::daemon::MountOptions::default(),
            })
            .unwrap()
            .reply
        {
            Reply::Mounted {
                token,
                ready: Some(ready),
                ..
            } => (token, *ready),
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

        // The table still lists it, so the mount is not gone: keep the export.
        let err = force(&service, token).unwrap_err();
        assert!(still_mounted(&err));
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
    match service
        .execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([seed; 32]).unwrap(),
            target: layerfs_protocol::daemon::BindTarget::Id(branch),
            place: layerfs_protocol::daemon::MountPlace::default(),
            options: layerfs_protocol::daemon::MountOptions::default(),
        })
        .unwrap()
        .reply
    {
        Reply::Mounted {
            token,
            ready: Some(ready),
            ..
        } => (token, ready.directory),
        other => panic!("{other:?}"),
    }
}

fn force(
    service: &layerfs_daemon::workspace::Service,
    token: layerfs_protocol::daemon::WorkspaceToken,
) -> Result<Reply, Failure> {
    service.unmount(token).map(|done| done.reply)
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
            force: Helper::words("true").unwrap(),
            flush: None,
        },
    );
    config.mount_table = Some(table.clone());
    let service = rig.service(Arc::new(ExportServing::start(config)));
    let (token, directory) = attached(&service, rig.branch, 44);
    assert_eq!(fs::read_to_string(&table).unwrap().trim(), directory);

    // Forced teardown may not close a still-listed export.
    let err = force(&service, token).unwrap_err();
    assert!(still_mounted(&err) && detail(&err).contains("still mounted"));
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
    let err = force(&service, token).unwrap_err();
    assert!(!still_mounted(&err) && detail(&err).contains("cannot verify detach"));
    assert_eq!(service.workspaces(), Some(1));
    assert!(Path::new(&directory).is_dir());
    drop(service);
    drop(rig);
    fs::remove_dir_all(base).unwrap();
}

/// A forced client unmount that fails without `busy` while the host still
/// lists the mount (macOS `umount -f` that cannot reach the mount point,
/// #1230) answers `unmount:still_mounted` (`Failed`) with what the helper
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

        let err = force(&service, token).unwrap_err();
        assert!(still_mounted(&err));
        assert!(detail(&err).contains("Permission denied"), "{err:?}");
        assert_eq!(runs(&count), 1);

        // Its cause gone, the next force asks for the detach once more.
        fs::remove_file(&blocked).unwrap();
        match force(&service, token).unwrap() {
            Reply::ForceUnmounted(_done) => {}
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
/// its own exit was then observed: its export is kept, and a later force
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
        let err = force(&service, token).unwrap_err();
        assert!(!still_mounted(&err), "{kill:?}: {err:?}");
        let pid: u32 = fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let reaped = || export.reaped_helpers().iter().any(|(p, _)| *p == pid);
        let said = |words: &str| detail(&err).contains(words);
        match kill {
            Kill::Running => {
                assert!(said("exit not observed"), "{err:?}");
                assert!(!said("exit reaped"), "{err:?}");
            }
            Kill::Reaped => {
                assert!(said("exit reaped"), "{err:?}");
                assert!(reaped(), "helper {pid} recorded as reaped");
            }
            Kill::Signaled => {
                assert!(said("signal"), "{err:?}");
                assert!(!said("did not finish"), "{err:?}");
            }
        }
        never_asked_again(&force(&service, token).unwrap_err());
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

/// Attaching an NFS export on a broken Workspace must refuse with
/// `workspace:broken` before launching any flush helper, matching FUSE.
#[test]
fn drain_export_refuses_broken_workspace_without_running_flush_helper() {
    let base = base("attach-broken");
    drop(fs::remove_dir_all(&base));
    fs::create_dir_all(base.join("src")).unwrap();
    fs::create_dir_all(base.join("mounts")).unwrap();
    fs::write(base.join("src/file"), b"fixture").unwrap();
    let count = base.join("flush.count");
    let rig = rig::Rig::new(
        &base.join("src"),
        &base.join("work"),
        Duration::from_secs(5),
    );
    let config = ExportServingConfig::new(
        base.join("mounts"),
        501,
        20,
        Mounter {
            mount: Helper::words("true").unwrap(),
            force: Helper::words("true").unwrap(),
            flush: Some(Helper(vec![
                "sh".into(),
                "-c".into(),
                format!("echo x >> {}", count.display()),
            ])),
        },
    );
    let service = rig.service(Arc::new(ExportServing::start(config)));
    let token = match service
        .execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([46; 32]).unwrap(),
            target: layerfs_protocol::daemon::BindTarget::Id(rig.branch),
            place: layerfs_protocol::daemon::MountPlace::default(),
            options: layerfs_protocol::daemon::MountOptions::default(),
        })
        .unwrap()
        .reply
    {
        Reply::Mounted { token, .. } => token,
        other => panic!("{other:?}"),
    };
    let op = service.operation(token).unwrap();
    let route = op.workspace().route();
    let _ = op
        .overlay()
        .call(
            route,
            layerfs_daemon::ServiceClass::General,
            None,
            |_| -> Result<(), layerfs_overlay::OverlayError> { panic!("nfs-broken-attach") },
        )
        .expect_err("panicking owner job breaks the Workspace");
    drop(op);

    let err = service
        .execute_control(&Request::Commit(
            layerfs_protocol::daemon::CommitControl {
                caller: None,
                token,
                force: false,
                message: None,
                expected: None,
            },
            None,
        ))
        .unwrap_err();
    match err {
        Failure::Kernel(refusal) => {
            assert_eq!(refusal.phase, "workspace:broken", "{refusal:?}");
            assert!(
                refusal.detail.contains("nfs-broken-attach"),
                "expected original broken cause, got {refusal:?}"
            );
        }
        other => panic!("expected workspace:broken refusal, got {other:?}"),
    }
    assert_eq!(
        runs(&count),
        0,
        "flush helper must not run for a broken Workspace"
    );

    drop(service);
    drop(rig);
    fs::remove_dir_all(base).unwrap();
}
