//! A command's process waits in its group until its caller has recorded how
//! to stop it: a caller that is gone or stopped before that leaves nothing
//! that runs, and nothing in the group of a Workspace that goes.
#![cfg(target_os = "linux")]
use crate::lifecycle::{namespaces_available, Fixture};
use layerfs_sandbox::cancel::{kill, ExecSlot, Stop};
use layerfs_sandbox::namespaces::Sandbox;
use layerfs_sandbox::{CommandIdentity, ExecRequest, SANDBOX_HOME};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

/// Runs a command that writes `ran` and stays; `told` gets its stop handle.
fn run(sandbox: &Sandbox, told: &mut dyn FnMut(&Stop) -> io::Result<()>) -> Result<i32, String> {
    let request = ExecRequest {
        identity: CommandIdentity { uid: 501, gid: 20 },
        arguments: ["/bin/sh", "-c", "echo > ran; exec sleep 600"]
            .map(String::from)
            .to_vec(),
        environment: Vec::new(),
        directory: SANDBOX_HOME.into(),
        stdin: None,
    };
    let slot = ExecSlot {
        workspace: "ws1",
        exec: "e1",
        spawned: told,
    };
    sandbox
        .run_in(&request, Some(slot), &mut Vec::new(), &mut Vec::new())
        .map(|exit| exit.code)
        .map_err(|failure| format!("{:?}", failure.cause))
}

fn path(stop: &Stop) -> PathBuf {
    match stop {
        Stop::Cgroup { path } => path.clone(),
        other => panic!("{other:?}"),
    }
}

fn processes(group: &Path) -> String {
    std::fs::read_to_string(group.join("cgroup.procs")).unwrap_or_default()
}

#[test]
fn a_command_whose_caller_is_gone_before_the_record_never_runs() {
    if let Some(reason) = namespaces_available() {
        eprintln!("SKIPPED namespaces held command: {reason}");
        return;
    }
    let fixture = Fixture::new("held-gone");
    let provider = fixture.provider().unwrap();
    let mut sandbox = fixture.launch(&provider, "sandbox-1").unwrap();
    let (at, told) = channel();
    let left = std::thread::scope(|scope| {
        let sandbox = &sandbox;
        // its ends of the streams close, as when the caller is killed
        let caller = scope.spawn(move || {
            run(sandbox, &mut |stop| {
                at.send((stop.clone(), processes(&path(stop)))).unwrap();
                panic!("the caller is gone")
            })
        });
        let (stop, waits) = told.recv_timeout(Duration::from_secs(10)).unwrap();
        let until = Instant::now() + Duration::from_secs(10);
        while !processes(&path(&stop)).is_empty() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        let left = processes(&path(&stop));
        kill(&stop).unwrap();
        assert!(caller.join().is_err());
        assert_ne!(waits, "", "the handle is of a process");
        left
    });
    assert_eq!(left, "", "it runs with no caller and no record");
    assert!(!sandbox.directory().join("tmp/ran").exists(), "it ran");
    sandbox.stop(5).unwrap();
    sandbox.delete().unwrap();
}

#[test]
fn a_workspace_goes_while_a_stopped_caller_has_not_recorded_its_command() {
    if let Some(reason) = namespaces_available() {
        eprintln!("SKIPPED namespaces held command: {reason}");
        return;
    }
    let fixture = Fixture::new("held-stopped");
    let provider = fixture.provider().unwrap();
    let mut sandbox = fixture.launch(&provider, "sandbox-1").unwrap();
    let ((at, stopped), (go, goes_on)) = (channel(), channel());
    let ran = std::thread::scope(|scope| {
        let sandbox = &sandbox;
        let caller = scope.spawn(move || {
            run(sandbox, &mut |stop| {
                at.send(path(stop)).unwrap();
                goes_on.recv().unwrap();
                Err(io::Error::other("the command's record was removed"))
            })
        });
        let group = stopped.recv_timeout(Duration::from_secs(10)).unwrap();
        let gone = sandbox.forget_workspace("ws1");
        let left = group.parent().unwrap().exists();
        go.send(()).unwrap();
        let ran = caller.join().unwrap();
        gone.unwrap();
        assert!(!left, "the Workspace's group stays");
        ran
    });
    assert!(ran.is_err(), "{ran:?}");
    assert!(!sandbox.directory().join("tmp/ran").exists(), "it ran");
    sandbox.stop(5).unwrap();
    sandbox.delete().unwrap();
}

/// Not even the kill's failure lets it run: what it waits for never comes.
#[test]
fn a_refused_command_that_the_kill_does_not_reach_never_runs() {
    if let Some(reason) = namespaces_available() {
        eprintln!("SKIPPED namespaces held command: {reason}");
        return;
    }
    let fixture = Fixture::new("held-unkilled");
    let provider = fixture.provider().unwrap();
    let mut sandbox = fixture.launch(&provider, "sandbox-1").unwrap();
    let mut at = PathBuf::new();
    let ran = run(&sandbox, &mut |stop| {
        // the write that kills the group goes nowhere
        at = path(stop).join("cgroup.kill");
        nix::mount::mount(
            Some("/dev/null"),
            &at,
            None::<&str>,
            nix::mount::MsFlags::MS_BIND,
            None::<&str>,
        )
        .unwrap();
        Err(io::Error::other("the command's record was removed"))
    });
    let _ = nix::mount::umount2(&at, nix::mount::MntFlags::MNT_DETACH);
    assert!(ran.is_err(), "{ran:?}");
    assert_eq!(processes(at.parent().unwrap()), "");
    assert!(!sandbox.directory().join("tmp/ran").exists(), "it ran");
    sandbox.stop(5).unwrap();
    sandbox.delete().unwrap();
}
