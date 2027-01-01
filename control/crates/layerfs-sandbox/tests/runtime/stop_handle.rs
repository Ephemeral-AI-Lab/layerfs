//! A command's stop handle on `native` (layerfs-project#113,
//! compute-plane 2.0 §5.3): a cancel ends the command's process group,
//! background children included, with SIGTERM within the grace and SIGKILL
//! after it, and a group with nothing left is `Ended` and not signalled.
//! A command whose cancel came before its handle was told (the slot refuses
//! it as interrupted) is ended as it starts and reports SIGKILL's exit
//! (macOS, where the native runtime runs).
#![cfg(any(target_os = "linux", target_os = "macos"))]
use layerfs_os::process::LocalProcess;
use layerfs_sandbox::cancel::{cancel, component, Cancelled, Stop};
#[cfg(target_os = "macos")]
use layerfs_sandbox::{
    cancel::ExecSlot,
    spawn::{Local, POST_EXIT_DRAIN},
    CommandIdentity, ExecRequest,
};
use nix::sys::signal::Signal;
use std::io::Read;
#[cfg(target_os = "macos")]
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

/// `script` in a process group of its own, and its stop handle.
fn group(script: &str) -> (Child, Stop) {
    let child = Command::new("/bin/sh")
        .args(["-c", script])
        .stdout(Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let leader = LocalProcess::observe(child.id()).unwrap();
    let stop = Stop::Group {
        pgid: child.id(),
        leader,
    };
    (child, stop)
}

/// Reaps `child` in the background, as an exec's owner waits for it, so
/// the leader is not left a zombie the group check would still count.
fn reaped(mut child: Child) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let _ = child.wait();
    })
}

#[test]
fn a_group_and_its_background_children_end_with_sigterm() {
    let (child, stop) = group("sleep 600 & sleep 600 & wait");
    let waiter = reaped(child);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(stop.form(), "group");
    let outcome = cancel(&stop, Duration::from_secs(5)).unwrap();
    assert_eq!(outcome, Cancelled::Signalled(Signal::SIGTERM));
    waiter.join().unwrap();
    // nothing of it is left: a second cancel finds it ended
    assert_eq!(
        cancel(&stop, Duration::from_secs(5)).unwrap(),
        Cancelled::Ended
    );
}

#[test]
fn a_group_that_ignores_sigterm_ends_with_sigkill_after_the_grace() {
    let (mut child, stop) = group("trap '' TERM; echo set; sleep 600 & wait; sleep 600");
    // the shell says when it ignores SIGTERM: one sent before would end it
    let mut said = [0; 4];
    child.stdout.take().unwrap().read_exact(&mut said).unwrap();
    assert_eq!(&said, b"set\n");
    let waiter = reaped(child);
    let outcome = cancel(&stop, Duration::from_millis(300)).unwrap();
    assert_eq!(outcome, Cancelled::Signalled(Signal::SIGKILL));
    waiter.join().unwrap();
}

#[test]
fn an_ended_group_is_not_signalled() {
    let (mut child, stop) = group("true");
    child.wait().unwrap();
    assert_eq!(
        cancel(&stop, Duration::from_secs(1)).unwrap(),
        Cancelled::Ended
    );
}

/// macOS takes a moment to end a process with much memory and refuses a
/// signal to its group meanwhile: nothing of it runs, so the cancel succeeds.
/// It guards `layerfs_os::process::processes`, which leaves such a process out.
#[cfg(target_os = "macos")]
#[test]
fn a_command_that_is_just_ending_is_not_refused() {
    for _ in 0..5 {
        let (mut child, stop) =
            group("exec perl -e '$|=1; $x = \"a\" x 200000000; print \"set\\n\"; sleep 600'");
        let mut said = [0; 4];
        child.stdout.take().unwrap().read_exact(&mut said).unwrap();
        let id = nix::unistd::Pid::from_raw(child.id() as i32);
        let waiter = reaped(child);
        nix::sys::signal::killpg(id, Signal::SIGKILL).unwrap();
        cancel(&stop, Duration::from_secs(1)).unwrap();
        waiter.join().unwrap();
    }
}

#[test]
fn a_leader_id_that_names_another_process_is_ended() {
    let (mut child, stop) = group("sleep 600");
    let Stop::Group { pgid, leader } = stop else {
        unreachable!()
    };
    // the same id with another start time: not this group
    let other = Stop::Group {
        pgid,
        leader: LocalProcess {
            start: leader.start + 1,
            ..leader
        },
    };
    assert_eq!(
        cancel(&other, Duration::from_secs(1)).unwrap(),
        Cancelled::Ended
    );
    // the whole group: a shell that forks `sleep` (dash) would leave it
    // holding the test's output for its 600 s
    nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pgid as i32), Signal::SIGKILL).unwrap();
    child.wait().unwrap();
}

#[test]
fn stop_handle_names_are_one_plain_path_component() {
    for good in ["exec-0123abcd", "a", "build_1.2", &"f".repeat(64)] {
        assert!(component(good), "{good}");
    }
    for bad in [
        "",
        ".",
        "..",
        ".hidden",
        "-x",
        "a/b",
        "a b",
        "ä",
        &"f".repeat(129),
    ] {
        assert!(!component(bad), "{bad}");
    }
}

#[cfg(target_os = "macos")]
#[test]
fn a_command_cancelled_before_its_handle_was_told_ends_as_it_starts() {
    let base = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("layerfs-stop-early-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("root")).unwrap();
    for dir in [base.clone(), base.join("root")] {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let daemon = base.join("daemon.sh");
    crate::script::write(
        &daemon,
        "#!/bin/sh\n[ \"$1\" = --config ] && [ -f \"$2\" ] || exit 3\necho \"LAYERFS_DAEMON_LISTEN 127.0.0.1:40404\"\nexec /bin/sleep 60\n",
        0o755,
    );
    let wait = Duration::from_secs(10);
    let mut sandbox = Local::process(base.join("root"))
        .unwrap()
        .naming("early")
        .unwrap()
        .create(&daemon, b"setup bytes", wait, Vec::new())
        .unwrap();
    let request = ExecRequest {
        // a command is never root (a Linux build container runs as root)
        identity: match nix::unistd::Uid::effective().as_raw() {
            0 => CommandIdentity {
                uid: 65534,
                gid: 65534,
            },
            uid => CommandIdentity {
                uid,
                gid: nix::unistd::Gid::effective().as_raw(),
            },
        },
        arguments: vec![
            "/bin/sh".into(),
            "-c".into(),
            "sleep 600 & sleep 600".into(),
        ],
        environment: Vec::new(),
        directory: sandbox.directory().display().to_string(),
        stdin: None,
    };
    let (sent, ran) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            // the command runs when its handle is told; a cancel came first
            let mut told = |stop: &Stop| {
                let Stop::Group { pgid, leader } = stop else {
                    panic!("{stop:?}")
                };
                assert_eq!(*pgid, leader.pid);
                assert!(leader.alive(), "the handle is told while it runs");
                Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "cancelled as it started",
                ))
            };
            let slot = ExecSlot {
                workspace: "ws1",
                exec: "e1",
                spawned: &mut told,
            };
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let exit = sandbox.run_in(&request, Some(slot), &mut out, &mut err);
            let _ = sent.send(exit.map(|exit| exit.code).map_err(|f| f.cause));
        });
        // it ends at once, as SIGKILL ended it, not after its 600 s
        let exit = ran.recv_timeout(Duration::from_secs(20));
        assert_eq!(format!("{exit:?}"), "Ok(Ok(137))");
    });
    sandbox.stop(1).unwrap();
    sandbox.delete().unwrap();
    std::fs::remove_dir_all(&base).unwrap();
}

#[cfg(target_os = "macos")]
fn stub_sandbox(tag: &str) -> (std::path::PathBuf, layerfs_sandbox::process::Sandbox) {
    let base = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("layerfs-stop-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("root")).unwrap();
    for dir in [base.clone(), base.join("root")] {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let daemon = base.join("daemon.sh");
    crate::script::write(
        &daemon,
        "#!/bin/sh\n[ \"$1\" = --config ] && [ -f \"$2\" ] || exit 3\necho \"LAYERFS_DAEMON_LISTEN 127.0.0.1:40404\"\nexec /bin/sleep 60\n",
        0o755,
    );
    let sandbox = Local::process(base.join("root"))
        .unwrap()
        .naming(tag)
        .unwrap()
        .create(&daemon, b"setup bytes", Duration::from_secs(10), Vec::new())
        .unwrap();
    (base, sandbox)
}

#[cfg(target_os = "macos")]
fn current_identity() -> CommandIdentity {
    match nix::unistd::Uid::effective().as_raw() {
        0 => CommandIdentity {
            uid: 65534,
            gid: 65534,
        },
        uid => CommandIdentity {
            uid,
            gid: nix::unistd::Gid::effective().as_raw(),
        },
    }
}

#[cfg(target_os = "macos")]
#[test]
fn root_exit_answers_while_background_child_holds_output_and_cancel_ends_it() {
    let (base, mut sandbox) = stub_sandbox("bg-output");
    let pid_file = sandbox.directory().join("child.pid");
    let sleep_secs = POST_EXIT_DRAIN.as_secs() + 6;
    let script = format!("sleep {sleep_secs} & echo $! > child.pid && echo hi");
    let request = ExecRequest {
        identity: current_identity(),
        arguments: vec!["/bin/sh".into(), "-c".into(), script],
        environment: Vec::new(),
        directory: sandbox.directory().display().to_string(),
        stdin: None,
    };
    let mut handle = None;
    let mut told = |stop: &Stop| {
        handle = Some(stop.clone());
        Ok(())
    };
    let slot = ExecSlot {
        workspace: "ws1",
        exec: "bg1",
        spawned: &mut told,
    };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let started = std::time::Instant::now();
    let exit = sandbox
        .run_in(&request, Some(slot), &mut out, &mut err)
        .unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(sleep_secs - 2),
        "exec waited for background sleep: {elapsed:?}"
    );
    assert_eq!(exit.code, 0);
    assert!(exit.output_held, "expected output_held=true");
    assert_eq!(out, b"hi\n");
    assert!(err.is_empty());

    let child_pid: u32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let child_proc = LocalProcess::observe(child_pid).unwrap();
    assert!(
        child_proc.alive(),
        "background child should still run after exec answers"
    );

    let stop = handle.expect("stop handle");
    let outcome = cancel(&stop, Duration::from_secs(5)).unwrap();
    assert_eq!(outcome, Cancelled::Signalled(Signal::SIGTERM));
    assert!(!child_proc.alive(), "cancel must end the background child");
    assert_eq!(
        cancel(&stop, Duration::from_secs(1)).unwrap(),
        Cancelled::Ended
    );

    // Normal command with no background child does not report output_held.
    let clean_req = ExecRequest {
        identity: current_identity(),
        arguments: vec!["/bin/sh".into(), "-c".into(), "echo clean".into()],
        environment: Vec::new(),
        directory: sandbox.directory().display().to_string(),
        stdin: None,
    };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let clean = sandbox.run(&clean_req, &mut out, &mut err).unwrap();
    assert_eq!(clean.code, 0);
    assert!(!clean.output_held);
    assert_eq!(out, b"clean\n");
    assert!(err.is_empty());

    sandbox.stop(1).unwrap();
    sandbox.delete().unwrap();
    std::fs::remove_dir_all(&base).unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn large_stdin_does_not_block_root_exit_when_descendant_holds_stdin_and_stop_ends_it() {
    let (base, mut sandbox) = stub_sandbox("bg-stdin");
    let big_stdin = vec![b'x'; 256 * 1024];

    // Normal command reading >64 KiB stdin receives every byte.
    let wc_req = ExecRequest {
        identity: current_identity(),
        arguments: vec!["/bin/sh".into(), "-c".into(), "wc -c".into()],
        environment: Vec::new(),
        directory: sandbox.directory().display().to_string(),
        stdin: Some(big_stdin.clone()),
    };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let wc_exit = sandbox.run(&wc_req, &mut out, &mut err).unwrap();
    assert_eq!(wc_exit.code, 0);
    assert!(!wc_exit.output_held);
    assert_eq!(String::from_utf8_lossy(&out).trim(), "262144");
    assert!(err.is_empty());

    // Root exits while a background descendant explicitly holds >64 KiB stdin
    // on fd 3 with stdout/stderr redirected away (`output_held` stays false).
    let pid_file = sandbox.directory().join("stdin_child.pid");
    let sleep_secs = POST_EXIT_DRAIN.as_secs() + 6;
    let script = format!(
        "exec 3<&0; (sleep {sleep_secs}; cat <&3 >/dev/null) </dev/null >/dev/null 2>&1 & echo $! > stdin_child.pid && echo hi"
    );
    let bg_req = ExecRequest {
        identity: current_identity(),
        arguments: vec!["/bin/sh".into(), "-c".into(), script],
        environment: Vec::new(),
        directory: sandbox.directory().display().to_string(),
        stdin: Some(big_stdin),
    };
    let mut handle = None;
    let mut told = |stop: &Stop| {
        handle = Some(stop.clone());
        Ok(())
    };
    let slot = ExecSlot {
        workspace: "ws1",
        exec: "bg-stdin",
        spawned: &mut told,
    };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let started = std::time::Instant::now();
    let exit = sandbox
        .run_in(&bg_req, Some(slot), &mut out, &mut err)
        .unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(sleep_secs - 2),
        "exec blocked on >64 KiB stdin or background child: {elapsed:?}"
    );
    assert_eq!(exit.code, 0);
    assert!(
        !exit.output_held,
        "redirected background child holding only stdin must not set output_held"
    );
    assert_eq!(out, b"hi\n");

    let stop = handle.expect("stop handle");
    assert!(layerfs_sandbox::cancel::running(&stop).unwrap());

    let child_pid: u32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let child_proc = LocalProcess::observe(child_pid).unwrap();
    assert!(
        child_proc.alive(),
        "background child should still run until Sandbox stop"
    );

    sandbox.stop(1).unwrap();
    sandbox.delete().unwrap();
    assert!(
        !child_proc.alive(),
        "Sandbox stop must end lingering background descendants"
    );
    std::fs::remove_dir_all(&base).unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn slow_sink_drains_all_closed_output_without_reporting_output_held() {
    use std::io::Write;
    struct SlowSink {
        delay: Duration,
        buf: Vec<u8>,
    }
    impl Write for SlowSink {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            std::thread::sleep(self.delay);
            self.buf.extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let (base, mut sandbox) = stub_sandbox("slow-sink");
    let expected = vec![b'a'; 24 * 1024];
    std::fs::write(sandbox.directory().join("payload.bin"), &expected).unwrap();
    let req = ExecRequest {
        identity: current_identity(),
        arguments: vec!["/bin/cat".into(), "payload.bin".into()],
        environment: Vec::new(),
        directory: sandbox.directory().display().to_string(),
        stdin: None,
    };
    let mut out = SlowSink {
        delay: Duration::from_millis(250),
        buf: Vec::new(),
    };
    let mut err = Vec::new();
    let exit = sandbox.run(&req, &mut out, &mut err).unwrap();
    assert_eq!(exit.code, 0);
    assert!(
        !exit.output_held,
        "already-closed foreground pipe must not report output_held"
    );
    assert_eq!(out.buf.len(), expected.len());
    assert_eq!(out.buf, expected);
    assert!(err.is_empty());

    sandbox.stop(1).unwrap();
    sandbox.delete().unwrap();
    std::fs::remove_dir_all(&base).unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn slow_sink_overlapping_root_exit_does_not_extend_post_exit_drain_for_held_pipe() {
    use std::io::Write;
    use std::path::PathBuf;
    use std::time::Instant;

    struct SlowSink {
        go: Option<PathBuf>,
        delay: Duration,
        after_sleep: Option<Instant>,
        buf: Vec<u8>,
    }
    impl Write for SlowSink {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.buf.extend_from_slice(data);
            if let Some(go) = self.go.take() {
                let mut pipe = std::fs::OpenOptions::new().write(true).open(go)?;
                pipe.write_all(b"\n")?;
                drop(pipe);
                std::thread::sleep(self.delay);
                self.after_sleep = Some(Instant::now());
            }
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let (base, mut sandbox) = stub_sandbox("slow-sink-held");
    let go = sandbox.directory().join("go");
    assert!(Command::new("mkfifo").arg(&go).status().unwrap().success());
    let sleep_secs = POST_EXIT_DRAIN.as_secs() + 6;
    let script = format!("sleep {sleep_secs} & echo $! > child.pid && echo hi && read _ < go");
    let req = ExecRequest {
        identity: current_identity(),
        arguments: vec!["/bin/sh".into(), "-c".into(), script],
        environment: Vec::new(),
        directory: sandbox.directory().display().to_string(),
        stdin: None,
    };
    let mut handle = None;
    let mut told = |stop: &Stop| {
        handle = Some(stop.clone());
        Ok(())
    };
    let slot = ExecSlot {
        workspace: "ws1",
        exec: "slow-held",
        spawned: &mut told,
    };
    let mut out = SlowSink {
        go: Some(go),
        delay: POST_EXIT_DRAIN * 2,
        after_sleep: None,
        buf: Vec::new(),
    };
    let mut err = Vec::new();
    let exit = sandbox
        .run_in(&req, Some(slot), &mut out, &mut err)
        .unwrap();
    let finished = Instant::now();
    let after_sleep = out.after_sleep.expect("slow sink must observe output");
    let tail = finished.saturating_duration_since(after_sleep);

    assert_eq!(exit.code, 0);
    assert!(exit.output_held, "expected output_held=true");
    assert_eq!(out.buf, b"hi\n");
    assert!(err.is_empty());
    assert!(
        tail < POST_EXIT_DRAIN / 2,
        "post-exit drain should anchor at root exit, not after slow sink: tail={tail:?}"
    );

    let stop = handle.expect("stop handle");
    let _ = cancel(&stop, Duration::from_secs(5)).unwrap();
    sandbox.stop(1).unwrap();
    sandbox.delete().unwrap();
    std::fs::remove_dir_all(&base).unwrap();
}
