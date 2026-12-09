//! `machine start` and `machine stop` over the Sandboxes on a machine (one
//! root, one build, 2026-12-09). A call other than `machine start` that
//! reaches a worker of another build is refused, naming the build it runs
//! and the start with this CLI that replaces it. `machine start` replaces
//! that worker with one started from the bundle beside this CLI and closes
//! the Sandboxes on the machine by their records (`closed`, `left`); never
//! refused for them. Over a worker that answers and is this CLI's build it
//! answers `unchanged` and changes nothing at the provider; it only closes
//! the home's records of the Sandboxes that worker no longer holds
//! ([`Reach::Lost`]), named in `closed` when there are any. A call other
//! than `machine start` never starts a stopped machine. `machine stop` closes the
//! Sandboxes through that worker first, stops the machine, then closes the
//! rest by their records. A stand-in `docker` and worker; no Engine runs.
#![cfg(all(feature = "machine", target_os = "macos"))]
use layerfs_home::disk;
use layerfs_home::names::MachineName;
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::Outcome;
use layerfs_home::reply::state::Reason;
use layerfs_machine::route::{read_frame_within, write_frame, MAX_HELLO};
use layerfs_machine::{ensure_built_ins, record::machine::MachineRecord, running};
use layerfs_machine::{Closed, Reach, Related};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};

fn none(_: &Path, _: &str) -> Result<Vec<String>, SdkRefusal> {
    Ok(Vec::new())
}

fn free(_: &Path, _: &str) -> Result<(), SdkRefusal> {
    Ok(())
}

/// Each close a machine call asked for, in turn.
static CLOSES: Mutex<Vec<Reach>> = Mutex::new(Vec::new());

/// The Sandboxes the stand-in worker no longer holds: what a close of
/// [`Reach::Lost`] closes.
static LOST: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// The Sandbox side's close: it closes one Sandbox named for how it was
/// reached, and by the records also skips a leftover of an earlier build.
fn close(_: &Path, _: &str, reach: Reach, _: &mut Events<'_>) -> Result<Closed, SdkRefusal> {
    CLOSES.lock().unwrap().push(reach);
    if reach == Reach::Lost {
        return Ok(Closed {
            closed: LOST.lock().unwrap().clone(),
            left: Vec::new(),
        });
    }
    Ok(Closed {
        closed: vec![format!("{reach:?}").to_lowercase()],
        left: match reach {
            Reach::Ended => vec!["Sandbox folder junk: its record could not be read".to_owned()],
            _ => Vec::new(),
        },
    })
}

const RELATED: Related = Related {
    stores_on: none,
    sandboxes_on: none,
    hosted_on: none,
    can_remove: free,
    close_on: close,
    can_change: free,
};

/// The docker calls after `before` (the calls file's text then) that
/// change a container: stop, remove or run one, or make its volume.
fn changes(root: &Path, before: &str) -> usize {
    let calls = fs::read_to_string(root.join("calls")).unwrap();
    let after = calls.strip_prefix(before).unwrap();
    after
        .lines()
        .filter(|call| ["stop", "rm", "kill", "run", "volume"].contains(call))
        .count()
}

fn texts(value: Option<&SdkValue>) -> Vec<String> {
    match value {
        Some(SdkValue::List(items)) => (items.iter())
            .map(|item| match item {
                SdkValue::Text(text) => text.clone(),
                other => panic!("{other:?}"),
            })
            .collect(),
        other => panic!("{other:?}"),
    }
}

fn docker() -> MachineName {
    MachineName::parse("docker").unwrap()
}

fn start(home: &Path) -> Outcome {
    let mut sink = |_| {};
    layerfs_machine::start(home, &docker(), RELATED, &mut Events::new(&mut sink))
}

fn stop(home: &Path) -> Outcome {
    let mut sink = |_| {};
    layerfs_machine::stop(home, &docker(), RELATED, &mut Events::new(&mut sink))
}

#[test]
fn a_start_replaces_a_worker_of_another_build_and_closes_its_sandboxes() {
    let root = std::env::temp_dir().join(format!("lfs-worker-replace-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("bin")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let stopped = Arc::new(AtomicBool::new(false));
    let stop_server = Arc::clone(&stopped);
    let runs = root.join("runs");
    let down = root.join("down");
    let server = std::thread::spawn(move || {
        let until = Instant::now() + Duration::from_secs(60);
        while !stop_server.load(Ordering::Relaxed) && Instant::now() < until {
            let (mut stream, _) = match listener.accept() {
                Ok(stream) => stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(e) => panic!("accept: {e}"),
            };
            stream.set_nonblocking(false).unwrap();
            let wait = Some(Duration::from_secs(1));
            stream.set_read_timeout(wait).unwrap();
            stream.set_write_timeout(wait).unwrap();
            // a container the fake reports gone has a worker that answers
            // nothing, until the next run
            if down.exists()
                || read_frame_within(&mut stream, MAX_HELLO)
                    .ok()
                    .flatten()
                    .is_none()
            {
                continue;
            }
            // the first worker container is of another build (protocol 2),
            // the one a later start runs is this build's
            let started = fs::read_to_string(&runs)
                .unwrap_or_default()
                .lines()
                .count();
            let protocol = if started >= 2 { 3 } else { 2 };
            let hello = SdkValue::map([
                ("ready", SdkValue::Bool(true)),
                ("protocol", SdkValue::Int(protocol)),
                ("bundle", SdkValue::text("abcd")),
            ]);
            let _ = write_frame(&mut stream, &hello);
            if protocol == 2 {
                assert!(
                    read_frame_within(&mut stream, MAX_HELLO).unwrap().is_none(),
                    "no request reaches a worker of another build"
                );
            }
        }
    });
    // `inspect` after a run or a stop reports the container gone
    let script = format!(
        r#"#!/bin/sh
echo "$3" >> '{root}/calls'
case "$3" in
  inspect) [ -f '{root}/runs' ] && : > '{root}/down'
    echo 'No such object' >&2; exit 1 ;;
  run) echo run >> '{root}/runs'; rm -f '{root}/down'; echo fake-owned-container ;;
  port) echo '127.0.0.1:{port}' ;;
  exec) case "$*" in
    *'/proc/net/tcp'*) printf 'alive\n0: 00000000:1B9E 00000000:0000 0A\n' ;;
    *) cat >/dev/null ;;
  esac ;;
esac
"#,
        root = root.display()
    );
    let docker_tool = root.join("bin/docker");
    fs::write(&docker_tool, script).unwrap();
    fs::set_permissions(&docker_tool, fs::Permissions::from_mode(0o755)).unwrap();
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

    // a stopped machine: a call that needs its worker is refused, the fix
    // `machine start`, and nothing is started or closed
    let refused = running(&h, "docker", RELATED).unwrap_err();
    assert_eq!(refused.code, "Unavailable", "{refused:?}");
    assert_eq!(
        refused.detail.get_text("fix"),
        Some("layerfs machine start docker")
    );
    assert!(!root.join("calls").exists() || changes(&root, "") == 0);
    assert!(CLOSES.lock().unwrap().is_empty(), "a call closes nothing");

    // the machine's worker is of another build: a call that needs it is
    // refused, naming the build it runs and the start that replaces it
    // (the first start starts the stopped machine, whose worker container
    // is of another build here; that start closes by records)
    start(&h).unwrap_err();
    assert_eq!(*CLOSES.lock().unwrap(), [Reach::Ended]);
    CLOSES.lock().unwrap().clear();
    let refused = running(&h, "docker", RELATED).unwrap_err();
    assert_eq!(refused.code, "Unavailable");
    // no runnable fix (review F5): the message names the start
    assert_eq!(refused.detail.get_text("fix"), None);
    assert_eq!(
        refused.message,
        "docker runs build abcd; `layerfs machine start docker` with the CLI you mean to use \
         replaces the worker and closes docker's Sandboxes"
    );
    let record = MachineRecord::of(&h, "docker").unwrap();
    assert_eq!(record.reason(), Some(Reason::Outdated));
    assert!(CLOSES.lock().unwrap().is_empty(), "a call closes nothing");
    let calls = fs::read_to_string(root.join("calls")).unwrap();

    // `machine start`: the worker is replaced from the bundle and the
    // Sandboxes on the machine are closed by their records
    let answer = start(&h).unwrap();
    assert_eq!(answer.get_text("outcome"), Some("started"), "{answer:?}");
    assert!(!answer.get_bool("unchanged"), "{answer:?}");
    assert!(changes(&root, &calls) > 0, "the old worker was replaced");
    assert_eq!(texts(answer.get("closed")), ["ended"], "{answer:?}");
    let left = texts(answer.get("left"));
    assert!(left[0].contains("Sandbox folder junk"), "{left:?}");
    assert!(answer.get("upgraded").is_none() && answer.get("sandboxes").is_none());
    assert_eq!(*CLOSES.lock().unwrap(), [Reach::Ended]);
    let record = MachineRecord::of(&h, "docker").unwrap();
    assert_eq!(record.reason(), None, "{record:?}");
    assert!(running(&h, "docker", RELATED).unwrap().is_some());

    // its worker this build's: `unchanged`, nothing touched; the Sandboxes
    // it no longer holds are looked for (none here), and none is named
    let calls = fs::read_to_string(root.join("calls")).unwrap();
    let answer = start(&h).unwrap();
    assert!(answer.get_bool("unchanged"), "{answer:?}");
    assert!(answer.get("closed").is_none(), "{answer:?}");
    assert_eq!(changes(&root, &calls), 0, "nothing was changed");
    assert_eq!(*CLOSES.lock().unwrap(), [Reach::Ended, Reach::Lost]);

    // the worker no longer holds Sandbox gone (a VM or Engine restart that
    // restarted it): still `unchanged`, nothing changed at the provider,
    // and the home's record of gone is closed, named in `closed`
    *LOST.lock().unwrap() = vec!["gone".to_owned()];
    let calls = fs::read_to_string(root.join("calls")).unwrap();
    let answer = start(&h).unwrap();
    assert!(answer.get_bool("unchanged"), "{answer:?}");
    assert_eq!(answer.get_text("outcome"), Some("unchanged"), "{answer:?}");
    assert_eq!(texts(answer.get("closed")), ["gone"], "{answer:?}");
    assert_eq!(changes(&root, &calls), 0, "nothing was changed");
    LOST.lock().unwrap().clear();
    CLOSES.lock().unwrap().retain(|reach| *reach != Reach::Lost);
    assert_eq!(*CLOSES.lock().unwrap(), [Reach::Ended]);

    // `machine stop`: closed through the worker, then the machine stopped,
    // then what the worker left closed by the records
    let answer = stop(&h).unwrap();
    assert_eq!(answer.get_text("outcome"), Some("stopped"), "{answer:?}");
    assert_eq!(
        texts(answer.get("closed")),
        ["ended", "worker"],
        "{answer:?}"
    );
    assert!(answer.get("stopped_sandboxes").is_none(), "{answer:?}");
    assert_eq!(answer.get("forced"), Some(&SdkValue::Bool(false)));
    assert_eq!(
        *CLOSES.lock().unwrap(),
        [Reach::Ended, Reach::Worker, Reach::Ended]
    );
    assert!(!disk::paths::worker_record(&h, "docker").exists());
    // a second stop: the built-in docker machine's record does not read
    // `stopped` (its container is its only provider), so the stop runs
    // again; its worker is gone, so nothing is closed through it, only by
    // the records
    let answer = stop(&h).unwrap();
    assert_eq!(answer.get_text("outcome"), Some("stopped"), "{answer:?}");
    assert_eq!(texts(answer.get("closed")), ["ended"], "{answer:?}");
    assert_eq!(
        *CLOSES.lock().unwrap(),
        [Reach::Ended, Reach::Worker, Reach::Ended, Reach::Ended]
    );

    stopped.store(true, Ordering::Relaxed);
    server.join().unwrap();
    std::env::set_var("PATH", path);
    std::env::remove_var("LAYERFS_BUILD");
    fs::remove_dir_all(root).unwrap();
}
