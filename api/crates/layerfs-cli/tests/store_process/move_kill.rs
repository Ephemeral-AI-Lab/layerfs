#![cfg(target_os = "linux")]
use crate::common;
use crate::invariants::{
    assert_settled_invariants, branch_heads, DoctorCheck, FileCheck, LeftoverScope, MountCheck,
    SettledExpect,
};

use common::{layerfs, run, tempdir, text, LAYERFS};
use layerfs_home::disk::paths;
use layerfs_home::json;
use layerfs_home::names::HOST_MACHINE;
use layerfs_protocol::sdk::SdkValue;
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use std::io::BufRead;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(60);

struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn call(home: &Path, words: &[&str]) -> SdkValue {
    let out = run(&mut layerfs(home, words));
    assert_eq!(
        out.status.code(),
        Some(0),
        "{words:?}: {}",
        text(&out.stderr)
    );
    json::parse(text(&out.stdout).trim())
        .unwrap_or_else(|e| panic!("{words:?}: {e:?}: {}", text(&out.stdout)))
}

fn noise(len: usize) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

struct WorkerProc {
    _child: Reaped,
    root: PathBuf,
}

fn spawn_worker(scratch: &Path, home: &Path, machine: &str) -> WorkerProc {
    let secret_path = scratch.join("worker-secret");
    std::fs::write(&secret_path, "s3cret\n").unwrap();
    std::fs::set_permissions(&secret_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let address = format!("127.0.0.1:{port}");
    let root = scratch.join("worker-root");
    let child = Reaped(
        Command::new(LAYERFS)
            .arg("worker")
            .env("LAYERFS_WORKER_LISTEN", &address)
            .env("LAYERFS_WORKER_SECRET", &secret_path)
            .env("LAYERFS_WORKER_ROOT", &root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn layerfs worker"),
    );

    let endpoint = layerfs_api::worker::Endpoint {
        address: address.parse().unwrap(),
        secret: "s3cret".to_owned(),
    };
    let deadline = Instant::now() + WAIT;
    loop {
        if layerfs_api::worker::ping(&endpoint).is_ok() {
            break;
        }
        assert!(Instant::now() < deadline, "worker did not listen");
        std::thread::sleep(Duration::from_millis(20));
    }

    let t = SdkValue::text;
    layerfs_home::disk::write_record(
        &paths::machine_record(home, machine),
        &SdkValue::map([
            ("name", t(machine)),
            ("platform", t("docker")),
            ("vm_name", t("layerfs-00000000-docker")),
            ("state", t("running")),
        ]),
    )
    .unwrap();
    layerfs_home::disk::write_record(
        &paths::worker_record(home, machine),
        &SdkValue::map([("address", t(&address)), ("secret", t("s3cret"))]),
    )
    .unwrap();
    WorkerProc {
        _child: child,
        root,
    }
}

fn setup_move_home(tag: &str) -> (PathBuf, PathBuf, WorkerProc, Vec<(String, String)>) {
    let home = tempdir(&format!("move-{tag}-home"));
    let scratch = tempdir(&format!("move-{tag}-scratch"));
    let src = scratch.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("a.txt"), b"the retained bytes\n").unwrap();
    std::fs::write(src.join("big.bin"), noise(12 << 20)).unwrap();

    call(&home, &["home", "init"]);
    let worker = spawn_worker(&scratch, &home, "docker");
    call(&home, &["store", "create", "s"]);
    call(&home, &["project", "init", "s/p", src.to_str().unwrap()]);
    let heads = branch_heads(&home, "s/p");
    (home, scratch, worker, heads)
}

fn spawn_move_until_phase(
    home: &Path,
    target: &str,
    wait_phase: &str,
) -> (Reaped, mpsc::Receiver<String>, Vec<String>) {
    let mut child = Reaped(
        Command::new(LAYERFS)
            .args([
                "store",
                "move",
                "s",
                target,
                "--json",
                "--progress",
                "--detail",
            ])
            .env("LAYERFS_ROOT", crate::root::root_of(home))
            .env("LAYERFS_PROGRESS_JSON", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn store move"),
    );
    let (tx, rx) = mpsc::channel();
    let stderr = child.0.stderr.take().expect("stderr");
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stderr).lines() {
            let Ok(line) = line else { return };
            if tx.send(line).is_err() {
                return;
            }
        }
    });
    let deadline = Instant::now() + WAIT;
    let mut seen = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let line = rx
            .recv_timeout(left)
            .unwrap_or_else(|_| panic!("no {wait_phase} phase within {WAIT:?}: {seen:?}"));
        let phase = json::parse(&line)
            .ok()
            .and_then(|ev| ev.get_text("phase").map(str::to_owned));
        seen.push(line);
        if phase.as_deref() == Some(wait_phase) {
            break;
        }
    }
    (child, rx, seen)
}

fn last_stderr_json(rx: &mpsc::Receiver<String>, seen: Vec<String>) -> SdkValue {
    let mut all = seen;
    while let Ok(line) = rx.recv_timeout(Duration::from_secs(5)) {
        all.push(line);
    }
    let line = all
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .rfind(|l| l.starts_with('{') && l.contains("\"error\""))
        .unwrap_or_else(|| panic!("no JSON refusal on stderr: {all:?}"));
    json::parse(line).unwrap()
}

fn wait_record_op_phase(home: &Path, store: &str, phase: &str, child: &mut Reaped) {
    let path = paths::store_record(home, store);
    let deadline = Instant::now() + WAIT;
    loop {
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(val) = json::parse(&text) {
                if val.get("op").and_then(|op| op.get_text("phase")) == Some(phase) {
                    return;
                }
            }
        }
        if let Some(st) = child.0.try_wait().unwrap() {
            panic!("move ended early waiting for op.phase={phase}: {st}");
        }
        assert!(Instant::now() < deadline, "op.phase never reached {phase}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn read_record_op_phase(home: &Path, store: &str) -> Option<String> {
    let text = std::fs::read_to_string(paths::store_record(home, store)).ok()?;
    let val = json::parse(&text).ok()?;
    val.get("op")
        .and_then(|op| op.get_text("phase"))
        .map(str::to_owned)
}

fn has_rx_phase(seen: &[String], want: &str) -> bool {
    seen.iter().any(|line| {
        json::parse(line)
            .ok()
            .and_then(|ev| ev.get_text("phase").map(|p| p == want))
            .unwrap_or(false)
    })
}

fn wait_rx_phase(
    rx: &mpsc::Receiver<String>,
    want: &str,
    seen: &mut Vec<String>,
    child: &mut Reaped,
) {
    if has_rx_phase(seen, want) {
        return;
    }
    let deadline = Instant::now() + WAIT;
    loop {
        let left = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(50));
        match rx.recv_timeout(left) {
            Ok(line) => {
                let matched = json::parse(&line)
                    .ok()
                    .and_then(|ev| ev.get_text("phase").map(|p| p == want))
                    .unwrap_or(false);
                seen.push(line);
                if matched {
                    return;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Some(st) = child.0.try_wait().unwrap() {
                    panic!("move ended early waiting for rx phase={want}: {st}; seen={seen:?}");
                }
                assert!(
                    Instant::now() < deadline,
                    "no {want} phase within {WAIT:?}: {seen:?}"
                );
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let st = child.0.try_wait().unwrap();
                panic!("move stderr closed waiting for phase={want}: status={st:?}; seen={seen:?}");
            }
        }
    }
}

/// Parks `store move s <target>` right before `record.write` by stepping
/// hand-over-hand across `store/s/lock` and the target's `.s.steps.lock`
/// so `Install` has finished on `target_root` while `record` has not
/// committed `machine = target`. Each phase's record write takes the Store
/// lock and each target step its step lock, so holding one of them stops
/// the move at a known point whatever the timing.
fn spawn_move_parked_at_record_write(
    home: &Path,
    target: &str,
    target_root: &Path,
    label: &str,
) -> (
    Reaped,
    mpsc::Receiver<String>,
    Vec<String>,
    layerfs_home::lock::entity::EntityLock,
) {
    let store_lock = paths::store_dir(home, "s").join("lock");
    let target_step_lock = paths::store_steps_lock(target_root, "s");
    let (mut child, rx, mut seen) = spawn_move_until_phase(home, target, "send");
    let mut held_store = layerfs_home::lock::entity::take(&store_lock, WAIT, label).unwrap();

    // the `send` event comes before its record write: the move may still
    // wait here for the Store lock to write `send`. The target's step lock
    // stops the first piece's write once it has.
    if read_record_op_phase(home, "s").as_deref() == Some("snapshot") {
        let held_dst_step =
            layerfs_home::lock::entity::take(&target_step_lock, WAIT, "park send write").unwrap();
        drop(held_store);
        wait_record_op_phase(home, "s", "send", &mut child);
        held_store = layerfs_home::lock::entity::take(&store_lock, WAIT, label).unwrap();
        drop(held_dst_step);
    }

    if read_record_op_phase(home, "s").as_deref() == Some("send") {
        wait_rx_phase(&rx, "verify", &mut seen, &mut child);
        let held_dst_step =
            layerfs_home::lock::entity::take(&target_step_lock, WAIT, "park verify").unwrap();
        drop(held_store);
        wait_record_op_phase(home, "s", "verify", &mut child);
        held_store = layerfs_home::lock::entity::take(&store_lock, WAIT, label).unwrap();
        drop(held_dst_step);
    }

    if read_record_op_phase(home, "s").as_deref() == Some("verify") {
        wait_rx_phase(&rx, "install", &mut seen, &mut child);
        let held_dst_step =
            layerfs_home::lock::entity::take(&target_step_lock, WAIT, "park install").unwrap();
        drop(held_store);
        wait_record_op_phase(home, "s", "install", &mut child);
        held_store = layerfs_home::lock::entity::take(&store_lock, WAIT, label).unwrap();
        drop(held_dst_step);
    }

    assert_eq!(
        read_record_op_phase(home, "s").as_deref(),
        Some("install"),
        "expected move to stop before record write (label={label}); seen={seen:?}"
    );
    wait_rx_phase(&rx, "record", &mut seen, &mut child);
    assert!(
        paths::store_file(target_root, "s").is_file(),
        "target never installed copy before record write (label={label})"
    );
    assert!(
        child.0.try_wait().unwrap().is_none(),
        "move exited while parked at record lock (label={label})"
    );
    (child, rx, seen, held_store)
}

/// Whether a process other than this test has `path` open: the move (a
/// source on this machine) or the worker (a worker's source) waiting for
/// the step lock the test holds.
fn opened_elsewhere(path: &Path) -> bool {
    let me = std::process::id().to_string();
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return false;
    };
    procs.flatten().any(|process| {
        let pid = process.file_name();
        let pid = pid.to_string_lossy();
        if pid == me || !pid.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        let Ok(fds) = std::fs::read_dir(process.path().join("fd")) else {
            return false;
        };
        fds.flatten()
            .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|to| to == path))
    })
}

/// Parks `store move s <target>` in its retire step, after the record names
/// the target (E2): the test holds the source's `.s.steps.lock`, which the
/// retire's delete (`Retire` here, `Remove` on a worker) takes first, and
/// returns once the process that runs that step has the lock file open and
/// waits for it. The move's stop check before the step has passed by then,
/// so the delete runs to its end once the lock goes (B4).
fn spawn_move_parked_at_retire(
    home: &Path,
    target: &str,
    source_root: &Path,
) -> (
    Reaped,
    mpsc::Receiver<String>,
    Vec<String>,
    layerfs_home::lock::entity::EntityLock,
) {
    let source_step_lock = paths::store_steps_lock(source_root, "s");
    // the snapshot, the only earlier source step that takes this lock, has
    // ended once `send` is shown
    let (mut child, rx, mut seen) = spawn_move_until_phase(home, target, "send");
    let held = layerfs_home::lock::entity::take(&source_step_lock, WAIT, "park retire").unwrap();
    wait_rx_phase(&rx, "retire", &mut seen, &mut child);
    let lock = std::fs::canonicalize(&source_step_lock).unwrap();
    let deadline = Instant::now() + WAIT;
    while !opened_elsewhere(&lock) {
        if let Some(st) = child.0.try_wait().unwrap() {
            panic!("move ended before its retire waited for the step lock: {st}; seen={seen:?}");
        }
        assert!(
            Instant::now() < deadline,
            "the retire never waited for {}",
            lock.display()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        read_record_op_phase(home, "s").as_deref(),
        Some("retire"),
        "{seen:?}"
    );
    assert!(
        paths::store_file(source_root, "s").is_file(),
        "the source's copy went before the park"
    );
    (child, rx, seen, held)
}

#[test]
fn move_push_and_pull_sigkill_before_at_and_after_commit() {
    let (home, scratch, worker, heads) = setup_move_home("sigkill");
    let store_lock = paths::store_dir(&home, "s").join("lock");

    // 1. Push before commit (`send`): SIGKILL
    let (mut child, _rx, _seen) = spawn_move_until_phase(&home, "docker", "send");
    wait_record_op_phase(&home, "s", "send", &mut child);
    child.0.kill().unwrap();
    let st = common::ended(&mut child.0);
    assert_eq!(st.signal(), Some(9));
    assert_settled_invariants(
        &home,
        "s",
        &SettledExpect {
            call: "store.move",
            phase: Some("send"),
            committed: false,
            machine: Some(HOST_MACHINE),
            retired: None,
            format_status: None,
            branch_heads: Some(("s/p", &heads)),
            file: Some(FileCheck::Read {
                project: "s/p",
                branch: "main",
                path: "/a.txt",
                expected_text: Some("the retained bytes\n"),
            }),
            mount: MountCheck::Host {
                project: "s/p",
                from_branch: "main",
                verify_path: Some("/a.txt"),
                verify_text: Some("the retained bytes\n"),
            },
            leftovers: None,
        },
    );
    call(&home, &["store", "move", "s", "docker"]);

    // 2. Pull before commit (`send`): SIGKILL
    let (mut child, _rx, _seen) = spawn_move_until_phase(&home, HOST_MACHINE, "send");
    wait_record_op_phase(&home, "s", "send", &mut child);
    child.0.kill().unwrap();
    let st = common::ended(&mut child.0);
    assert_eq!(st.signal(), Some(9));
    assert_settled_invariants(
        &home,
        "s",
        &SettledExpect {
            call: "store.move",
            phase: Some("send"),
            committed: false,
            machine: Some("docker"),
            retired: None,
            format_status: None,
            branch_heads: Some(("s/p", &heads)),
            file: Some(FileCheck::Read {
                project: "s/p",
                branch: "main",
                path: "/a.txt",
                expected_text: Some("the retained bytes\n"),
            }),
            mount: MountCheck::NotApplicable("Store is on worker docker"),
            leftovers: None,
        },
    );
    call(&home, &["store", "move", "s", HOST_MACHINE]);

    // 3. Push at commit (`record` write held by Store lock): SIGKILL
    let _ = &store_lock;
    let (mut child, _rx, _seen, held) =
        spawn_move_parked_at_record_write(&home, "docker", &worker.root, "move push commit");
    child.0.kill().unwrap();
    assert_eq!(common::ended(&mut child.0).signal(), Some(9));
    drop(held);
    assert_settled_invariants(
        &home,
        "s",
        &SettledExpect {
            call: "store.move",
            phase: Some("install"),
            committed: false,
            machine: Some(HOST_MACHINE),
            retired: None,
            format_status: None,
            branch_heads: Some(("s/p", &heads)),
            file: Some(FileCheck::Read {
                project: "s/p",
                branch: "main",
                path: "/a.txt",
                expected_text: Some("the retained bytes\n"),
            }),
            mount: MountCheck::Host {
                project: "s/p",
                from_branch: "main",
                verify_path: Some("/a.txt"),
                verify_text: Some("the retained bytes\n"),
            },
            leftovers: None,
        },
    );
    call(&home, &["store", "move", "s", "docker"]);
    assert_settled_invariants(
        &home,
        "s",
        &SettledExpect {
            call: "store.move",
            phase: None,
            committed: true,
            machine: Some("docker"),
            retired: Some(true),
            format_status: None,
            branch_heads: Some(("s/p", &heads)),
            file: Some(FileCheck::Read {
                project: "s/p",
                branch: "main",
                path: "/a.txt",
                expected_text: Some("the retained bytes\n"),
            }),
            mount: MountCheck::NotApplicable("Store is on worker docker"),
            leftovers: Some(LeftoverScope {
                other_root: Some(&worker.root),
                doctor: DoctorCheck::None,
            }),
        },
    );

    // 4. Pull at commit (`record` write held by Store lock): SIGKILL
    let (mut child, _rx, _seen, held) =
        spawn_move_parked_at_record_write(&home, HOST_MACHINE, &home, "move pull commit");
    child.0.kill().unwrap();
    assert_eq!(common::ended(&mut child.0).signal(), Some(9));
    drop(held);
    assert_settled_invariants(
        &home,
        "s",
        &SettledExpect {
            call: "store.move",
            phase: Some("install"),
            committed: false,
            machine: Some("docker"),
            retired: None,
            format_status: None,
            branch_heads: Some(("s/p", &heads)),
            file: Some(FileCheck::Read {
                project: "s/p",
                branch: "main",
                path: "/a.txt",
                expected_text: Some("the retained bytes\n"),
            }),
            mount: MountCheck::NotApplicable("Store is on worker docker"),
            leftovers: None,
        },
    );
    call(&home, &["store", "move", "s", HOST_MACHINE]);
    assert_settled_invariants(
        &home,
        "s",
        &SettledExpect {
            call: "store.move",
            phase: None,
            committed: true,
            machine: Some(HOST_MACHINE),
            retired: Some(true),
            format_status: None,
            branch_heads: Some(("s/p", &heads)),
            file: Some(FileCheck::Read {
                project: "s/p",
                branch: "main",
                path: "/a.txt",
                expected_text: Some("the retained bytes\n"),
            }),
            mount: MountCheck::Host {
                project: "s/p",
                from_branch: "main",
                verify_path: Some("/a.txt"),
                verify_text: Some("the retained bytes\n"),
            },
            leftovers: Some(LeftoverScope {
                other_root: Some(&worker.root),
                doctor: DoctorCheck::StoreOnly,
            }),
        },
    );

    // 5. Push after commit (`retire`, parked before the source's delete):
    // SIGKILL -> the copy stays, unchanged rerun + compact cleans the leftover
    let (mut child, _rx, _seen, held) = spawn_move_parked_at_retire(&home, "docker", &home);
    child.0.kill().unwrap();
    assert_eq!(common::ended(&mut child.0).signal(), Some(9));
    drop(held);
    // the delete would have run in the killed process itself
    assert!(paths::store_file(&home, "s").is_file());
    assert_settled_invariants(
        &home,
        "s",
        &SettledExpect {
            call: "store.move",
            phase: Some("retire"),
            committed: true,
            machine: Some("docker"),
            retired: Some(false),
            format_status: None,
            branch_heads: Some(("s/p", &heads)),
            file: Some(FileCheck::Read {
                project: "s/p",
                branch: "main",
                path: "/a.txt",
                expected_text: Some("the retained bytes\n"),
            }),
            mount: MountCheck::NotApplicable("Store is on worker docker"),
            leftovers: None,
        },
    );
    let same = call(&home, &["store", "move", "s", "docker", "--detail"]);
    assert_eq!(same.get_text("outcome"), Some("unchanged"), "{same:?}");
    call(&home, &["store", "compact", "s"]);
    assert_settled_invariants(
        &home,
        "s",
        &SettledExpect {
            call: "store.move",
            phase: None,
            committed: true,
            machine: Some("docker"),
            retired: Some(true),
            format_status: None,
            branch_heads: Some(("s/p", &heads)),
            file: Some(FileCheck::Read {
                project: "s/p",
                branch: "main",
                path: "/a.txt",
                expected_text: Some("the retained bytes\n"),
            }),
            mount: MountCheck::NotApplicable("Store is on worker docker"),
            leftovers: Some(LeftoverScope {
                other_root: Some(&worker.root),
                doctor: DoctorCheck::None,
            }),
        },
    );

    // 6. Pull after commit (`retire`, the worker's `Remove` sent and parked
    // on the step lock): SIGKILL -> the worker deletes its copy once the lock
    // goes, but the killed move never recorded it, so the record keeps the
    // copy unretired; unchanged rerun + compact clean the leftover entry
    let (mut child, _rx, _seen, held) =
        spawn_move_parked_at_retire(&home, HOST_MACHINE, &worker.root);
    child.0.kill().unwrap();
    assert_eq!(common::ended(&mut child.0).signal(), Some(9));
    drop(held);
    let gone = paths::store_dir(&worker.root, "s");
    let deadline = Instant::now() + WAIT;
    while gone.exists() {
        assert!(
            Instant::now() < deadline,
            "the worker's sent Remove never ran"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_settled_invariants(
        &home,
        "s",
        &SettledExpect {
            call: "store.move",
            phase: Some("retire"),
            committed: true,
            machine: Some(HOST_MACHINE),
            retired: Some(false),
            format_status: None,
            branch_heads: Some(("s/p", &heads)),
            file: Some(FileCheck::Read {
                project: "s/p",
                branch: "main",
                path: "/a.txt",
                expected_text: Some("the retained bytes\n"),
            }),
            mount: MountCheck::Host {
                project: "s/p",
                from_branch: "main",
                verify_path: Some("/a.txt"),
                verify_text: Some("the retained bytes\n"),
            },
            leftovers: None,
        },
    );
    let same = call(&home, &["store", "move", "s", HOST_MACHINE, "--detail"]);
    assert_eq!(same.get_text("outcome"), Some("unchanged"), "{same:?}");
    call(&home, &["store", "compact", "s"]);
    assert_settled_invariants(
        &home,
        "s",
        &SettledExpect {
            call: "store.move",
            phase: None,
            committed: true,
            machine: Some(HOST_MACHINE),
            retired: Some(true),
            format_status: None,
            branch_heads: Some(("s/p", &heads)),
            file: Some(FileCheck::Read {
                project: "s/p",
                branch: "main",
                path: "/a.txt",
                expected_text: Some("the retained bytes\n"),
            }),
            mount: MountCheck::Host {
                project: "s/p",
                from_branch: "main",
                verify_path: Some("/a.txt"),
                verify_text: Some("the retained bytes\n"),
            },
            leftovers: Some(LeftoverScope {
                other_root: Some(&worker.root),
                doctor: DoctorCheck::StoreOnly,
            }),
        },
    );

    drop(worker);
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn move_signals_sigint_and_sigterm_stop_cleanly() {
    let (home, scratch, worker, heads) = setup_move_home("signals");
    let store_lock = paths::store_dir(&home, "s").join("lock");

    // 1. SIGINT during `send` (before commit)
    let (mut child, rx, seen) = spawn_move_until_phase(&home, "docker", "send");
    kill(Pid::from_raw(child.0.id() as i32), Signal::SIGINT).unwrap();
    let st = common::ended(&mut child.0);
    assert_eq!(st.code(), Some(130), "{st:?}");
    let refusal = last_stderr_json(&rx, seen);
    assert_eq!(refusal.get_text("error"), Some("Stopped"), "{refusal:?}");
    assert_eq!(
        refusal.get("detail").and_then(|d| d.get("committed")),
        Some(&SdkValue::Bool(false))
    );
    assert_settled_invariants(
        &home,
        "s",
        &SettledExpect {
            call: "store.move",
            phase: Some("send"),
            committed: false,
            machine: Some(HOST_MACHINE),
            retired: None,
            format_status: None,
            branch_heads: Some(("s/p", &heads)),
            file: Some(FileCheck::Read {
                project: "s/p",
                branch: "main",
                path: "/a.txt",
                expected_text: Some("the retained bytes\n"),
            }),
            mount: MountCheck::Host {
                project: "s/p",
                from_branch: "main",
                verify_path: Some("/a.txt"),
                verify_text: Some("the retained bytes\n"),
            },
            leftovers: None,
        },
    );

    // 2. SIGTERM while held at `record` write (at commit)
    let _ = &store_lock;
    let (mut child, rx, seen, held) =
        spawn_move_parked_at_record_write(&home, "docker", &worker.root, "move sigterm commit");
    // the lock goes only once the move has taken its signal and asked its
    // stop, so the waiting record write cannot take the freed lock first
    // (layerfs-project#373 N6); the stopped move then settles its `op` under
    // the Store lock with the lock's bounded wait (B6), so the lock goes
    // before the move is waited for
    common::signal_taken(&mut child.0, Signal::SIGTERM);
    drop(held);
    let st = common::ended(&mut child.0);
    assert_eq!(st.code(), Some(130), "{st:?}");
    let refusal = last_stderr_json(&rx, seen);
    assert_eq!(refusal.get_text("error"), Some("Stopped"), "{refusal:?}");
    assert_eq!(
        refusal.get("detail").and_then(|d| d.get("committed")),
        Some(&SdkValue::Bool(false))
    );
    assert_eq!(
        refusal.get("detail").and_then(|d| d.get_text("phase")),
        Some("record"),
        "{refusal:?}"
    );
    // the stopped move settled its own `op` once the lock was free (B6), so
    // `last_op` names the phase its answer named
    assert_settled_invariants(
        &home,
        "s",
        &SettledExpect {
            call: "store.move",
            phase: Some("record"),
            committed: false,
            machine: Some(HOST_MACHINE),
            retired: None,
            format_status: None,
            branch_heads: Some(("s/p", &heads)),
            file: Some(FileCheck::Read {
                project: "s/p",
                branch: "main",
                path: "/a.txt",
                expected_text: Some("the retained bytes\n"),
            }),
            mount: MountCheck::Host {
                project: "s/p",
                from_branch: "main",
                verify_path: Some("/a.txt"),
                verify_text: Some("the retained bytes\n"),
            },
            leftovers: None,
        },
    );

    // 3. SIGTERM at `retire` (after commit), with the move parked in the
    // retire's delete (E2): the stop check before the delete has passed, so
    // the delete and the bookkeeping that records it run to their end and
    // the move answers it moved (B4, S2). A stop before the delete is sent
    // is stage_stop's `AfterRecord` case.
    let (mut child, _rx, _seen, held) = spawn_move_parked_at_retire(&home, "docker", &home);
    kill(Pid::from_raw(child.0.id() as i32), Signal::SIGTERM).unwrap();
    drop(held);
    let st = common::ended(&mut child.0);
    let mut answer = String::new();
    std::io::Read::read_to_string(&mut child.0.stdout.take().unwrap(), &mut answer).unwrap();
    assert_eq!(st.code(), Some(0), "{st:?} {answer}");
    let answer = json::parse(answer.trim()).unwrap();
    assert_eq!(answer.get_text("outcome"), Some("moved"), "{answer:?}");
    assert!(
        !paths::store_file(&home, "s").exists(),
        "the move finished, so the source's copy is gone"
    );
    assert_settled_invariants(
        &home,
        "s",
        &SettledExpect {
            call: "store.move",
            phase: None,
            committed: true,
            machine: Some("docker"),
            retired: Some(true),
            format_status: None,
            branch_heads: Some(("s/p", &heads)),
            file: Some(FileCheck::Read {
                project: "s/p",
                branch: "main",
                path: "/a.txt",
                expected_text: Some("the retained bytes\n"),
            }),
            mount: MountCheck::NotApplicable("Store is on worker docker"),
            leftovers: None,
        },
    );
    call(&home, &["store", "compact", "s"]);
    assert!(!paths::store_file(&home, "s").exists());
    assert_settled_invariants(
        &home,
        "s",
        &SettledExpect {
            call: "store.move",
            phase: None,
            committed: true,
            machine: Some("docker"),
            retired: Some(true),
            format_status: None,
            branch_heads: Some(("s/p", &heads)),
            file: Some(FileCheck::Read {
                project: "s/p",
                branch: "main",
                path: "/a.txt",
                expected_text: Some("the retained bytes\n"),
            }),
            mount: MountCheck::NotApplicable("Store is on worker docker"),
            leftovers: Some(LeftoverScope {
                other_root: Some(&worker.root),
                doctor: DoctorCheck::None,
            }),
        },
    );

    drop(worker);
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&scratch);
}
