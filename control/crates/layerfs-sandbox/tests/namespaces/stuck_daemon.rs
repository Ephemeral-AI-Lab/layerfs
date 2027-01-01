//! A Sandbox whose killed daemon waits on its own Workspace mount: no signal
//! ends such a process, so ending its FUSE connection is what lets the
//! Sandbox be removed (the helper's `free` stage) and what frees it when a
//! new daemon takes its place in a Sandbox that stays (`clear`).
//! It needs root, `/dev/fuse` and cgroup v2; without them it says SKIPPED.
#![cfg(target_os = "linux")]
use crate::{
    lifecycle::Fixture,
    stuck_fuse::{ended, script, waiting, Freed},
};
use layerfs_os::process::LocalProcess;
use layerfs_sandbox::{namespaces::NamespaceProvider, Daemon, Runtime, Sandbox, SANDBOX_MOUNTS};
use nix::sys::signal::Signal;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

/// Longer than a killed process takes to end, shorter than the wait after
/// which a stop gives up.
const SOON: Duration = Duration::from_secs(3);

fn unavailable() -> Option<&'static str> {
    if !nix::unistd::Uid::effective().is_root() {
        return Some("not root");
    }
    if !Path::new("/dev/fuse").exists() {
        return Some("no /dev/fuse");
    }
    let cgroup = Path::new("/sys/fs/cgroup/cgroup.controllers").exists();
    (!cgroup).then_some("no cgroup v2")
}

/// A Sandbox that is gone when dropped, however its test ended.
struct Running(Sandbox, Option<Freed>);

impl Drop for Running {
    fn drop(&mut self) {
        // what waits first: nothing else ends it when the test failed
        drop(self.1.take());
        let _ = self.0.stop(0);
        let _ = self.0.delete();
    }
}

/// A Sandbox with one stand-in daemon that waits on Workspace `a`: the
/// Sandbox, its daemon and the process that waits.
fn stuck(fixture: &Fixture, provider: NamespaceProvider) -> (Running, Daemon, LocalProcess) {
    let at = format!("{SANDBOX_MOUNTS}/a");
    let body = format!("#!/bin/sh\n{}", script(&at, "/var/tmp/requests"));
    crate::script::write(&fixture.daemon, &body, 0o755);
    let launched = fixture.launch(&provider, "stuck").unwrap();
    let mut env = Running(Sandbox::Namespaces(Box::new(launched)), None);
    let daemon = Runtime::Namespaces(provider)
        .start_daemon(&env.0, fixture.request("shop"))
        .unwrap_or_else(|failure| panic!("daemon start: {:?}", failure.cause));
    let shell = daemon.process().unwrap();
    env.1 = Some(Freed::later(shell, Path::new(SANDBOX_MOUNTS)));
    (env, daemon, waiting(shell))
}

#[test]
fn a_sandbox_ends_while_its_killed_daemon_waits_on_its_own_mount() {
    if let Some(reason) = unavailable() {
        eprintln!("SKIPPED stuck daemon: {reason}");
        return;
    }
    let fixture = Fixture::new("stuck-end");
    let provider = fixture.provider().unwrap();
    let (mut env, _daemon, waits) = stuck(&fixture, provider);
    let stopped = env.0.stop(0);
    assert!(
        stopped.is_ok(),
        "the stop: {:?}",
        stopped.unwrap_err().cause
    );
    assert!(!waits.alive(), "the waiting process outlived its Sandbox");
    env.0.delete().unwrap();
}

#[test]
fn clearing_a_killed_daemons_mounts_ends_what_waits_on_them() {
    if let Some(reason) = unavailable() {
        eprintln!("SKIPPED stuck daemon: {reason}");
        return;
    }
    let fixture = Fixture::new("stuck-clear");
    let provider = fixture.provider().unwrap();
    let (mut env, mut daemon, waits) = stuck(&fixture, provider);
    waits.signal(Signal::SIGKILL).unwrap();
    // Single-Store reclaim stops the daemon before clearing the mounts.
    daemon.stop(0).unwrap();
    assert!(daemon.process().unwrap().gone());
    assert!(
        !ended(waits, Duration::from_millis(500)),
        "nothing waits on the mount: the test proves nothing"
    );
    env.0
        .clear_mounts(&[PathBuf::from(SANDBOX_MOUNTS).join("a")])
        .unwrap();
    assert!(ended(waits, SOON), "a killed process still waits on it");
    env.0.live().unwrap();
    env.0.stop(0).unwrap();
    env.0.delete().unwrap();
}
