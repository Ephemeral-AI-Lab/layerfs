//! Records layout 4 on the namespaces backend: one Sandbox runs a daemon
//! per Store. Two daemons (stubs that each mount a tmpfs Workspace at
//! `SANDBOX_MOUNTS/<name>` in the Sandbox's mount namespace, as a daemon's
//! FUSE mount is made there) run side by side; each is a child of the inner
//! init stage, not of the machine's PID 1; commands see both mounts;
//! killing one leaves the other and its mount; the dead one's mount is
//! cleared inside the Sandbox (`Sandbox::clear_mounts`, the helper's
//! `clear` stage); a start that finds a folder no record names (an earlier
//! start whose caller crashed before saving its record) stops that start's
//! daemon and starts again; and the Sandbox's `cgroup.kill` ends them all.
//! Same conditions as `lifecycle.rs`: root, `/dev/fuse`, cgroup v2 and
//! `user.max_user_namespaces=0`; without them it says SKIPPED.
#![cfg(target_os = "linux")]
use crate::lifecycle::{run, unavailable, Fixture};
use layerfs_os::process::LocalProcess;
use layerfs_sandbox::{namespaces::Sandbox, Daemon, LaunchRequest, Runtime, SANDBOX_MOUNTS};
use std::{fs, path::PathBuf, time::Duration};

/// A stub daemon: mounts a tmpfs at `SANDBOX_MOUNTS/<its setup's text>`
/// with a marker in it, says its listener line and sleeps. The shell stays
/// (no `exec`), so its command line keeps `--config <setup>` as a real
/// daemon's does. It speaks only once its sleep runs: a child that has not
/// left the shell yet has that command line too, and would count as a second
/// daemon.
const STUB: &str = "#!/bin/sh
name=$(cat \"$2\")
mkdir -p /layerfs/workspaces/$name || exit 3
mount -t tmpfs tmpfs /layerfs/workspaces/$name || exit 4
echo $name > /layerfs/workspaces/$name/marker
/bin/sleep 300 &
until read -r runs < /proc/$!/comm && [ \"$runs\" = sleep ]; do :; done
echo LAYERFS_DAEMON_LISTEN 127.0.0.1:40404
wait
";

fn request(fixture: &Fixture, store: &str, workspace: &str) -> LaunchRequest {
    LaunchRequest {
        name: store.to_owned(),
        daemon_config: workspace.as_bytes().to_vec(),
        ..fixture.request(store)
    }
}

fn start(runtime: &Runtime, env: &layerfs_sandbox::Sandbox, request: LaunchRequest) -> Daemon {
    runtime
        .start_daemon(env, request)
        .unwrap_or_else(|failure| panic!("daemon start: {:?}", failure.cause))
}

/// The parent of host process `pid`, from its `/proc` status.
fn parent(pid: u32) -> u32 {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    (status.lines())
        .find_map(|line| line.strip_prefix("PPid:"))
        .and_then(|value| value.trim().parse().ok())
        .unwrap()
}

/// Waits up to 5 s for `process` to be gone.
fn gone(process: LocalProcess) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while process.alive() {
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

fn marker(env: &Sandbox, name: &str) -> (i32, String) {
    let path = format!("{SANDBOX_MOUNTS}/{name}/marker");
    let (code, out, _) = run(env, &["/bin/cat", &path], &[]);
    (code, out)
}

#[test]
fn two_stores_daemons_share_one_sandbox_and_end_alone_or_together() {
    if let Some(reason) = unavailable() {
        eprintln!("SKIPPED namespaces daemons: {reason}");
        return;
    }
    let fixture = Fixture::new("daemons");
    crate::script::write(&fixture.daemon, STUB, 0o755);
    let provider = fixture.provider().unwrap();
    let launched = fixture.launch(&provider, "two").unwrap();
    let inner = launched.inner().expect("the inner init stage").pid;
    let env = layerfs_sandbox::Sandbox::Namespaces(Box::new(launched));
    let runtime = Runtime::Namespaces(provider);
    let shop = start(&runtime, &env, request(&fixture, "shop", "a"));
    let docs = start(&runtime, &env, request(&fixture, "docs", "b"));
    let (a, b) = (shop.process().unwrap(), docs.process().unwrap());
    assert_ne!(a.pid, b.pid);
    // each daemon's parent is the Sandbox's inner stage: its end is reaped
    // there, not by the machine's PID 1
    assert_eq!(parent(a.pid), inner, "the shop daemon's parent");
    assert_eq!(parent(b.pid), inner, "the docs daemon's parent");
    let layerfs_sandbox::Sandbox::Namespaces(handle) = &env else {
        unreachable!("a namespaces launch");
    };
    // commands see both daemons' mounts
    assert_eq!(marker(handle, "a"), (0, "a\n".to_owned()));
    assert_eq!(marker(handle, "b"), (0, "b\n".to_owned()));

    // one killed behind control's back: the other and its mount stay
    a.signal(nix::sys::signal::Signal::SIGKILL).unwrap();
    assert!(gone(a), "the shop daemon outlived KILL");
    assert!(b.alive(), "the docs daemon ended with the shop one");
    assert_eq!(marker(handle, "b"), (0, "b\n".to_owned()));
    // its mount outlives it until it is cleared inside the Sandbox
    assert_eq!(marker(handle, "a"), (0, "a\n".to_owned()));
    let points = [PathBuf::from(format!("{SANDBOX_MOUNTS}/a"))];
    env.clear_mounts(&points).unwrap();
    assert_ne!(
        marker(handle, "a").0,
        0,
        "the dead daemon's mount is still seen"
    );
    assert_eq!(marker(handle, "b"), (0, "b\n".to_owned()));
    // a point outside the mount home is refused, and nothing is touched
    let outside = [PathBuf::from("/var/tmp")];
    assert!(env.clear_mounts(&outside).is_err());

    // A folder left before a process was spawned is also reclaimed: the
    // next start does not fail AlreadyExists.
    fs::create_dir_all(fixture.directory("two").join("daemon/empty")).unwrap();
    let empty = start(&runtime, &env, request(&fixture, "empty", "empty"));
    assert!(empty.process().unwrap().alive());

    // a start whose caller crashed before saving its record left the
    // folder and a running daemon: the next start stops that daemon by
    // what the folder holds, removes the folder and starts again
    let orphan = start(&runtime, &env, request(&fixture, "wiki", "c"));
    let first = orphan.process().unwrap();
    drop(orphan);
    let again = start(&runtime, &env, request(&fixture, "wiki", "c2"));
    let second = again.process().unwrap();
    assert!(gone(first), "the unrecorded start's daemon still runs");
    assert!(second.alive());
    assert_ne!(first.pid, second.pid);
    assert_eq!(marker(handle, "c2"), (0, "c2\n".to_owned()));

    // the Sandbox's cgroup.kill ends every daemon
    let mut env = env;
    env.stop(5).unwrap();
    assert!(gone(b), "the docs daemon outlived the Sandbox");
    assert!(gone(second), "the wiki daemon outlived the Sandbox");
    env.delete().unwrap();
    assert!(!fixture.directory("two").exists());
}
