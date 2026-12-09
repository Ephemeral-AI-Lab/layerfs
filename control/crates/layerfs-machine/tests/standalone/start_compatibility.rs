//! A started or already-running incompatible worker is never declared ready.
#![cfg(all(feature = "machine", target_os = "macos"))]
use layerfs_home::disk;
use layerfs_home::reply::state::{Reason, State};
use layerfs_machine::route::{read_frame_within, write_frame, MAX_HELLO};
use layerfs_machine::{ensure_built_ins, record::machine::MachineRecord, running, Related};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

fn none(_: &Path, _: &str) -> Result<Vec<String>, SdkRefusal> {
    Ok(Vec::new())
}

fn free(_: &Path, _: &str) -> Result<(), SdkRefusal> {
    Ok(())
}

const RELATED: Related = Related {
    stores_on: none,
    sandboxes_on: none,
    hosted_on: none,
    can_remove: free,
    close_on: |_, _, _, _| Ok(layerfs_machine::Closed::default()),
    can_change: free,
};

/// `machine.start` of machine `name`: the one call that starts a machine.
fn start(home: &Path, name: &str) -> layerfs_home::reply::outcome::Outcome {
    let mut sink = |_| {};
    let name = layerfs_home::names::MachineName::parse(name).unwrap();
    layerfs_machine::start(
        home,
        &name,
        RELATED,
        &mut layerfs_home::reply::events::Events::new(&mut sink),
    )
}

#[test]
fn incompatible_start_retains_custody_and_second_start_never_replays_provider_work() {
    let root = std::env::temp_dir().join(format!("lfs-start-compat-{}", std::process::id()));
    fs::create_dir_all(root.join("bin")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let stopped = Arc::new(AtomicBool::new(false));
    let stop = Arc::clone(&stopped);
    let server = std::thread::spawn(move || {
        let until = Instant::now() + Duration::from_secs(8);
        while !stop.load(Ordering::Relaxed) && Instant::now() < until {
            let (mut stream, _) = match listener.accept() {
                Ok(stream) => stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(e) => panic!("accept: {e}"),
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            if read_frame_within(&mut stream, MAX_HELLO)
                .ok()
                .flatten()
                .is_none()
            {
                continue;
            }
            write_frame(
                &mut stream,
                &SdkValue::map([
                    ("ready", SdkValue::Bool(true)),
                    ("protocol", SdkValue::Int(2)),
                    ("bundle", SdkValue::text("abcd")),
                ]),
            )
            .unwrap();
            assert!(
                read_frame_within(&mut stream, MAX_HELLO).unwrap().is_none(),
                "no request reaches an incompatible worker"
            );
        }
    });
    let script = format!(
        r#"#!/bin/sh
echo "$3" >> '{root}/calls'
case "$3" in
  inspect) echo 'No such object' >&2; exit 1 ;;
  run) echo fake-owned-container ;;
  port) echo '127.0.0.1:{port}' ;;
  exec) case "$*" in
    *'/proc/net/tcp'*) printf 'alive\n0: 00000000:1B9E 00000000:0000 0A\n' ;;
    *) cat >/dev/null ;;
  esac ;;
esac
"#,
        root = root.display()
    );
    let docker = root.join("bin/docker");
    fs::write(&docker, script).unwrap();
    fs::set_permissions(&docker, fs::Permissions::from_mode(0o755)).unwrap();
    // a build folder: its bundle is `bundle/linux-<arch>/`
    let build = root.join("build");
    let bundle = (build.join("bundle")).join(format!("linux-{}", std::env::consts::ARCH));
    fs::create_dir_all(&bundle).unwrap();
    for name in ["layerfs", "layerfs-daemon", "layerfs-sandbox-helper"] {
        fs::write(bundle.join(name), b"").unwrap();
    }
    fs::write(
        bundle.join("bundle.json"),
        r#"{"hash":"abcd","protocol":3}"#,
    )
    .unwrap();
    std::env::set_var("LAYERFS_BUILD", &build);
    let path = std::env::var_os("PATH").unwrap();
    std::env::set_var(
        "PATH",
        format!("{}:{}", root.join("bin").display(), path.to_string_lossy()),
    );
    let h = root.join("home");
    let id = disk::ensure(&h).unwrap().id;
    ensure_built_ins(&h, &id).unwrap();
    MachineRecord::of(&h, "docker")
        .unwrap()
        .with("image", SdkValue::text("test-base"))
        .write(&h)
        .unwrap();
    let first = start(&h, "docker").unwrap_err();
    assert_eq!(first.code, "Unavailable");
    // the worker it started is of another build: its bundle is stale, and
    // no command alone fixes that, so the message names the rebuild first
    assert_eq!(first.detail.get_text("fix"), None, "{}", first.message);
    assert!(
        first.message.contains("linux_bundle.py"),
        "{}",
        first.message
    );
    let record = MachineRecord::of(&h, "docker").unwrap();
    assert_eq!(record.reason(), Some(Reason::Outdated));
    assert!(record.op().is_none(), "the start's op is dropped");
    assert!(
        matches!(
            record.status(false, 0),
            State::Broken {
                reason: Reason::Outdated,
                ..
            }
        ),
        "recorded broken, outdated"
    );
    assert!(
        disk::paths::worker_record(&h, "docker").is_file(),
        "endpoint remains in custody for explicit stop/remove"
    );
    let calls = fs::read_to_string(root.join("calls")).unwrap();
    let second = running(&h, "docker", RELATED).unwrap_err();
    assert_eq!(second.code, "Unavailable");
    // no runnable fix (review F5): the message names the start
    assert_eq!(second.detail.get_text("fix"), None);
    // a call other than `machine start` that reaches a worker of another
    // build names the build it runs and the start that replaces it
    assert!(
        second.message.starts_with("docker runs build ")
            && second.message.ends_with(
                "; `layerfs machine start docker` with the CLI you mean to use replaces the worker and closes docker's Sandboxes"
            ),
        "{}",
        second.message
    );
    assert_eq!(
        fs::read_to_string(root.join("calls")).unwrap(),
        calls,
        "no second provider attempt"
    );
    stopped.store(true, Ordering::Relaxed);
    server.join().unwrap();
    std::env::set_var("PATH", path);
    std::env::remove_var("LAYERFS_BUILD");
    fs::remove_dir_all(root).unwrap();
}
