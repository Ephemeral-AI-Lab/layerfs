#![cfg(target_os = "linux")]
use crate::common;
use common::{layerfs, run, tempdir, text, LAYERFS};
use layerfs_home::disk::paths;
use layerfs_home::json;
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

fn wait_phase_from_rx(rx: &mpsc::Receiver<String>, wait_phase: &str, seen: &mut Vec<String>) {
    let deadline = Instant::now() + WAIT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let line = rx
            .recv_timeout(left)
            .unwrap_or_else(|_| panic!("no {wait_phase} phase: {seen:?}"));
        let phase = json::parse(&line)
            .ok()
            .and_then(|ev| ev.get_text("phase").map(str::to_owned));
        seen.push(line);
        if phase.as_deref() == Some(wait_phase) {
            break;
        }
    }
}

fn spawn_until_phase(
    home: &Path,
    args: &[&str],
    wait_phase: &str,
) -> (Reaped, mpsc::Receiver<String>, Vec<String>) {
    let mut full = Vec::with_capacity(args.len() + 3);
    full.extend_from_slice(args);
    full.extend_from_slice(&["--json", "--progress", "--detail"]);
    let mut child = Reaped(
        Command::new(LAYERFS)
            .args(&full)
            .env("LAYERFS_ROOT", crate::root::root_of(home))
            .env("LAYERFS_PROGRESS_JSON", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("spawn {full:?}: {e}")),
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
    let mut seen = Vec::new();
    wait_phase_from_rx(&rx, wait_phase, &mut seen);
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

#[test]
fn project_init_worker_sigkill_and_sigint_before_and_after_commit() {
    let home = tempdir("init-wk-home");
    let scratch = tempdir("init-wk-scratch");
    let src = scratch.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("a.txt"), b"init bytes\n").unwrap();
    std::fs::write(src.join("big.bin"), noise(16 << 20)).unwrap();

    call(&home, &["home", "init"]);
    let worker = spawn_worker(&scratch, &home, "docker");
    call(&home, &["store", "create", "s", "--machine", "docker"]);

    // 1. Before commit (`send`): SIGKILL
    let (mut child, _rx, _seen) = spawn_until_phase(
        &home,
        &["project", "init", "s/p1", src.to_str().unwrap()],
        "send",
    );
    child.0.kill().unwrap();
    assert_eq!(common::ended(&mut child.0).signal(), Some(9));
    assert_eq!(
        call(&home, &["store", "get", "s"]).get_text("state"),
        Some("ready")
    );
    let list = call(&home, &["project", "list", "--store", "s"]);
    let items = match list.get("items") {
        Some(SdkValue::List(items)) => items,
        other => panic!("unexpected project list items: {other:?}"),
    };
    assert_eq!(items.len(), 1, "{list:?}");
    assert_eq!(items[0].get_text("state"), Some("broken"), "{list:?}");
    assert_eq!(items[0].get_text("reason"), Some("unresolved"), "{list:?}");
    call(&home, &["project", "init", "s/p1", src.to_str().unwrap()]);
    assert_eq!(
        call(&home, &["file", "read", "s/p1", "main", "/a.txt"]).get_text("text"),
        Some("init bytes\n")
    );

    // 2. Before commit (`send`): SIGINT -> exit 130, Stopped { phase: "send", committed: false }
    let (mut child, rx, seen) = spawn_until_phase(
        &home,
        &["project", "init", "s/p2", src.to_str().unwrap()],
        "send",
    );
    kill(Pid::from_raw(child.0.id() as i32), Signal::SIGINT).unwrap();
    let st = common::ended(&mut child.0);
    assert_eq!(st.code(), Some(130), "{st:?}");
    let refusal = last_stderr_json(&rx, seen);
    assert_eq!(refusal.get_text("error"), Some("Stopped"), "{refusal:?}");
    assert_eq!(
        refusal.get("detail").and_then(|d| d.get("committed")),
        Some(&SdkValue::Bool(false))
    );
    call(&home, &["store", "compact", "s"]);
    call(&home, &["project", "init", "s/p2", src.to_str().unwrap()]);

    // 3. After commit (`record`): SIGKILL when `record` phase starts -> converges via next init.
    let (mut child, _rx, _seen) = spawn_until_phase(
        &home,
        &["project", "init", "s/p3", src.to_str().unwrap()],
        "record",
    );
    let _ = child.0.kill();
    let st = common::ended(&mut child.0);
    if st.signal() == Some(9) {
        let got = call(&home, &["project", "get", "s/p3"]);
        assert!(
            matches!(got.get_text("state"), Some("broken" | "ready")),
            "{got:?}"
        );
    }
    let converged = call(
        &home,
        &["project", "init", "s/p3", src.to_str().unwrap(), "--detail"],
    );
    assert_eq!(
        converged.get_text("outcome"),
        Some("unchanged"),
        "{converged:?}"
    );
    assert_eq!(
        call(&home, &["file", "read", "s/p3", "main", "/a.txt"]).get_text("text"),
        Some("init bytes\n")
    );
    let _ = worker.root;
    drop(worker);
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn project_init_local_sigkill_after_commit_and_project_export_stops() {
    let home = tempdir("init-exp-home");
    let scratch = tempdir("init-exp-scratch");
    let src = scratch.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("a.txt"), b"local init\n").unwrap();
    std::fs::write(src.join("big.bin"), noise(12 << 20)).unwrap();

    call(&home, &["home", "init"]);
    call(&home, &["store", "create", "s"]);

    // 1. Local project.init killed at `record` (after Store tx committed): converges cleanly.
    let (mut child, _rx, _seen) = spawn_until_phase(
        &home,
        &["project", "init", "s/p", src.to_str().unwrap()],
        "record",
    );
    let _ = child.0.kill();
    let st = common::ended(&mut child.0);
    if st.signal() == Some(9) {
        let got = call(&home, &["project", "get", "s/p"]);
        assert!(
            matches!(got.get_text("state"), Some("broken" | "ready")),
            "{got:?}"
        );
    }
    let rerun = call(
        &home,
        &["project", "init", "s/p", src.to_str().unwrap(), "--detail"],
    );
    assert_eq!(rerun.get_text("outcome"), Some("unchanged"), "{rerun:?}");
    assert_eq!(
        call(&home, &["file", "read", "s/p", "main", "/a.txt"]).get_text("text"),
        Some("local init\n")
    );

    // 2. project.export SIGKILL during `export` (before commit)
    let dest1 = scratch.join("exp-kill");
    let (mut child, _rx, _seen) = spawn_until_phase(
        &home,
        &["project", "export", "s/p", dest1.to_str().unwrap()],
        "export",
    );
    child.0.kill().unwrap();
    assert_eq!(common::ended(&mut child.0).signal(), Some(9));
    assert!(
        !dest1.exists(),
        "killed export must not publish destination"
    );
    assert_eq!(
        call(&home, &["store", "get", "s"]).get_text("state"),
        Some("ready")
    );

    // 3. project.export SIGTERM during `export` -> exit 130, Stopped { phase: "export", committed: false }
    let dest2 = scratch.join("exp-term");
    let (mut child, rx, seen) = spawn_until_phase(
        &home,
        &["project", "export", "s/p", dest2.to_str().unwrap()],
        "export",
    );
    kill(Pid::from_raw(child.0.id() as i32), Signal::SIGTERM).unwrap();
    let st = common::ended(&mut child.0);
    assert_eq!(st.code(), Some(130), "{st:?}");
    let refusal = last_stderr_json(&rx, seen);
    assert_eq!(refusal.get_text("error"), Some("Stopped"), "{refusal:?}");
    assert_eq!(
        refusal.get("detail").and_then(|d| d.get_text("phase")),
        Some("export")
    );
    assert_eq!(
        refusal.get("detail").and_then(|d| d.get("committed")),
        Some(&SdkValue::Bool(false))
    );
    assert!(
        !dest2.exists(),
        "stopped export must not publish destination"
    );

    // 4. Rerun project.export sweeps dead staging dirs and succeeds.
    let dest3 = scratch.join("exp-ok");
    let out = call(
        &home,
        &["project", "export", "s/p", dest3.to_str().unwrap()],
    );
    assert_eq!(out.get_int("file_count"), Some(2));
    assert!(dest3.join("big.bin").is_file());
    let leftovers: Vec<_> = std::fs::read_dir(&scratch)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".layerfs-export-")
        })
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&scratch);
}
