//! `backup.create` killed between the upload that replaced the bucket's copy
//! and the record write that names it in the Store's link. The real
//! `layerfs` process is parked there: the test takes the Store's record lock
//! once the upload starts, so the create's last record write waits for it,
//! sees the bucket hold the new copy, and `SIGKILL`s the process. The next
//! `backup create` of the Store must replace that copy, which this home
//! made, instead of refusing it as a copy this home did not last move.
//!
//! Needs the `LAYERFS_REMOTE_*` variables `layerfs-store`'s
//! `tests/minio_service.sh` prints; without them the test says NOT_RUN and
//! passes.
use crate::common;
use crate::invariants::{
    assert_settled_invariants, branch_heads, DoctorCheck, FileCheck, LeftoverScope, MountCheck,
    SettledExpect,
};

use common::{layerfs, remove_home, run, run_with_stdin, tempdir, text, LAYERFS};
use layerfs_home::disk::paths;
use layerfs_home::json;
use layerfs_home::names::HOST_MACHINE;
use layerfs_protocol::sdk::SdkValue;
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use std::io::BufRead;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How long each wait of the test may take before it is a hang.
const WAIT: Duration = Duration::from_secs(60);

/// A child process, killed and reaped if the test ends before it does.
struct Reaped(std::process::Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// `layerfs <words>` on `home`, parsing the one-line JSON result.
fn call(home: &Path, words: &[&str]) -> SdkValue {
    let out = run(&mut layerfs(home, words));
    assert_eq!(
        out.status.code(),
        Some(0),
        "{words:?}: {}",
        text(&out.stderr)
    );
    json::parse(text(&out.stdout).trim())
        .unwrap_or_else(|error| panic!("{words:?}: {error:?}: {}", text(&out.stdout)))
}

/// The sha256 of the bucket's copy of file `s`, as `backup list` reads it.
fn listed_sha256(home: &Path) -> Option<String> {
    let listed = call(home, &["backup", "list", "--bucket", "b", "--detail"]);
    let Some(SdkValue::List(items)) = listed.get("items") else {
        panic!("backup list: {listed:?}");
    };
    items
        .iter()
        .find(|item| item.get_text("file") == Some("s"))
        .and_then(|item| item.get_text("sha256").map(str::to_owned))
}

#[test]
fn a_create_killed_after_its_upload_leaves_a_copy_the_next_create_replaces() {
    let (Ok(endpoint), Ok(bucket), Ok(access), Ok(secret)) = (
        std::env::var("LAYERFS_REMOTE_ENDPOINT"),
        std::env::var("LAYERFS_REMOTE_BUCKET"),
        std::env::var("LAYERFS_REMOTE_ACCESS_KEY"),
        std::env::var("LAYERFS_REMOTE_SECRET_KEY"),
    ) else {
        eprintln!("NOT_RUN: LAYERFS_REMOTE_ENDPOINT / LAYERFS_REMOTE_BUCKET unset");
        return;
    };
    let home = tempdir("backup-kill-home");
    let source = tempdir("backup-kill-src");
    std::fs::write(
        source.join("a.txt"),
        b"a project the second backup carries\n",
    )
    .unwrap();
    call(&home, &["store", "create", "s"]);
    let url = format!("{endpoint}/{bucket}/kill-{}", std::process::id());
    let connected = run_with_stdin(
        &mut layerfs(
            &home,
            &[
                "backup",
                "connect",
                "b",
                &url,
                "--access-key",
                &access,
                "--key-stdin",
            ],
        ),
        secret.as_bytes(),
    );
    assert!(connected.status.success(), "{}", text(&connected.stderr));
    let first = call(&home, &["backup", "create", "s", "b", "--detail"]);
    let first_sha = first.get_text("sha256").expect("sha256").to_owned();
    // the Store changes, so the next snapshot is another copy
    call(&home, &["project", "init", "s/p", source.to_str().unwrap()]);
    let heads = branch_heads(&home, "s/p");

    let mut child = Reaped(
        Command::new(LAYERFS)
            .args(["backup", "create", "s", "b", "--progress"])
            .env("LAYERFS_ROOT", crate::root::root_of(&home))
            .env("LAYERFS_PROGRESS_JSON", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the real backup.create process"),
    );
    let (lines, seen) = mpsc::channel();
    let stderr = child.0.stderr.take().expect("its stderr");
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stderr).lines() {
            let Ok(line) = line else { return };
            if lines.send(line).is_err() {
                return;
            }
        }
    });
    let deadline = Instant::now() + WAIT;
    let mut output = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let line = seen
            .recv_timeout(left)
            .unwrap_or_else(|_| panic!("no upload phase within {WAIT:?}: {output:?}"));
        let phase = json::parse(&line)
            .ok()
            .and_then(|event| event.get_text("phase").map(str::to_owned));
        output.push(line);
        if phase.as_deref() == Some("upload") {
            break;
        }
    }
    // the create's last record write now waits for this lock
    let store_lock = paths::store_dir(&home, "s").join("lock");
    let held = layerfs_home::lock::entity::take(&store_lock, WAIT, "the test's hold")
        .expect("the Store's record lock");
    let deadline = Instant::now() + WAIT;
    loop {
        if listed_sha256(&home).is_some_and(|sha| sha != first_sha) {
            break;
        }
        if let Some(status) = child.0.try_wait().expect("the child's status") {
            panic!("backup.create ended before it was killed: {status}: {output:?}");
        }
        assert!(
            Instant::now() < deadline,
            "the bucket never held the new copy"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    child.0.kill().expect("SIGKILL the backup.create process");
    let status = child.0.wait().expect("the killed process exits");
    assert_eq!(status.signal(), Some(9), "{status:?}");
    drop(held);
    assert_settled_invariants(
        &home,
        "s",
        &SettledExpect {
            call: "backup.create",
            phase: Some("upload"),
            committed: true,
            machine: Some(HOST_MACHINE),
            retired: None,
            format_status: None,
            branch_heads: Some(("s/p", &heads)),
            file: Some(FileCheck::Read {
                project: "s/p",
                branch: "main",
                path: "/a.txt",
                expected_text: Some("a project the second backup carries\n"),
            }),
            mount: MountCheck::Host {
                project: "s/p",
                from_branch: "main",
                verify_path: Some("/a.txt"),
                verify_text: Some("a project the second backup carries\n"),
            },
            leftovers: None,
        },
    );

    // the copy in the bucket is the one this home made: the next create
    // replaces it
    let next = call(&home, &["backup", "create", "s", "b", "--detail"]);
    assert_eq!(next.get_text("outcome"), Some("created"), "{next:?}");
    let next_sha = next.get_text("sha256").expect("sha256").to_owned();
    assert_eq!(listed_sha256(&home).as_deref(), Some(next_sha.as_str()));
    let store = call(&home, &["store", "get", "s"]);
    assert_eq!(store.get_text("state"), Some("ready"), "{store:?}");
    assert_settled_invariants(
        &home,
        "s",
        &SettledExpect {
            call: "backup.create",
            phase: None,
            committed: true,
            machine: Some(HOST_MACHINE),
            retired: None,
            format_status: None,
            branch_heads: Some(("s/p", &heads)),
            file: Some(FileCheck::Read {
                project: "s/p",
                branch: "main",
                path: "/a.txt",
                expected_text: Some("a project the second backup carries\n"),
            }),
            mount: MountCheck::Host {
                project: "s/p",
                from_branch: "main",
                verify_path: Some("/a.txt"),
                verify_text: Some("a project the second backup carries\n"),
            },
            leftovers: Some(LeftoverScope {
                other_root: None,
                doctor: DoctorCheck::All,
            }),
        },
    );
    remove_home(&home);
    std::fs::remove_dir_all(&source).unwrap();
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

fn spawn_backup_until_phase(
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
    let deadline = Instant::now() + WAIT;
    let mut seen = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let line = rx
            .recv_timeout(left)
            .unwrap_or_else(|_| panic!("no {wait_phase} phase for {args:?}: {seen:?}"));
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

fn wait_rx_phase(rx: &mpsc::Receiver<String>, wait_phase: &str, seen: &mut Vec<String>) {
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
fn backup_create_stopped_during_upload_before_commit() {
    let (Ok(endpoint), Ok(bucket), Ok(access), Ok(secret)) = (
        std::env::var("LAYERFS_REMOTE_ENDPOINT"),
        std::env::var("LAYERFS_REMOTE_BUCKET"),
        std::env::var("LAYERFS_REMOTE_ACCESS_KEY"),
        std::env::var("LAYERFS_REMOTE_SECRET_KEY"),
    ) else {
        eprintln!("NOT_RUN: LAYERFS_REMOTE_ENDPOINT / LAYERFS_REMOTE_BUCKET unset");
        return;
    };
    let home = tempdir("backup-upload-stop-home");
    let source = tempdir("backup-upload-stop-src");
    std::fs::write(source.join("a.txt"), b"before commit upload\n").unwrap();
    std::fs::write(source.join("noise.bin"), noise(32 << 20)).unwrap();

    call(&home, &["store", "create", "s"]);
    let url = format!("{endpoint}/{bucket}/upload-stop-{}", std::process::id());
    let connected = run_with_stdin(
        &mut layerfs(
            &home,
            &[
                "backup",
                "connect",
                "b",
                &url,
                "--access-key",
                &access,
                "--key-stdin",
            ],
        ),
        secret.as_bytes(),
    );
    assert!(connected.status.success(), "{}", text(&connected.stderr));
    call(&home, &["project", "init", "s/p", source.to_str().unwrap()]);
    let heads = branch_heads(&home, "s/p");

    // 1. SIGKILL during `upload` (before commit): bucket stays empty, Store ready, rerun creates.
    let (mut child, _rx, _seen) =
        spawn_backup_until_phase(&home, &["backup", "create", "s", "b"], "upload");
    child.0.kill().unwrap();
    assert_eq!(child.0.wait().unwrap().signal(), Some(9));
    assert_eq!(listed_sha256(&home), None, "upload must not have completed");
    assert_settled_invariants(
        &home,
        "s",
        &SettledExpect {
            call: "backup.create",
            phase: Some("upload"),
            committed: false,
            machine: Some(HOST_MACHINE),
            retired: None,
            format_status: None,
            branch_heads: Some(("s/p", &heads)),
            file: Some(FileCheck::Read {
                project: "s/p",
                branch: "main",
                path: "/a.txt",
                expected_text: Some("before commit upload\n"),
            }),
            mount: MountCheck::Host {
                project: "s/p",
                from_branch: "main",
                verify_path: Some("/a.txt"),
                verify_text: Some("before commit upload\n"),
            },
            leftovers: None,
        },
    );

    // 2. SIGINT during `upload` -> exit 130, Stopped { phase: "upload", committed: false }
    let (mut child, rx, seen) =
        spawn_backup_until_phase(&home, &["backup", "create", "s", "b"], "upload");
    kill(Pid::from_raw(child.0.id() as i32), Signal::SIGINT).unwrap();
    let st = child.0.wait().unwrap();
    assert_eq!(st.code(), Some(130), "{st:?}");
    let refusal = last_stderr_json(&rx, seen);
    assert_eq!(refusal.get_text("error"), Some("Stopped"), "{refusal:?}");
    assert_eq!(
        refusal.get("detail").and_then(|d| d.get_text("phase")),
        Some("upload")
    );
    assert_eq!(
        refusal.get("detail").and_then(|d| d.get("committed")),
        Some(&SdkValue::Bool(false))
    );
    assert_settled_invariants(
        &home,
        "s",
        &SettledExpect {
            call: "backup.create",
            phase: Some("upload"),
            committed: false,
            machine: Some(HOST_MACHINE),
            retired: None,
            format_status: None,
            branch_heads: Some(("s/p", &heads)),
            file: Some(FileCheck::Read {
                project: "s/p",
                branch: "main",
                path: "/a.txt",
                expected_text: Some("before commit upload\n"),
            }),
            mount: MountCheck::Host {
                project: "s/p",
                from_branch: "main",
                verify_path: Some("/a.txt"),
                verify_text: Some("before commit upload\n"),
            },
            leftovers: None,
        },
    );

    // 3. Rerun succeeds and compact/doctor leave zero leftovers.
    let next = call(&home, &["backup", "create", "s", "b", "--detail"]);
    assert_eq!(next.get_text("outcome"), Some("created"), "{next:?}");
    call(&home, &["store", "compact", "s"]);
    assert_settled_invariants(
        &home,
        "s",
        &SettledExpect {
            call: "backup.create",
            phase: None,
            committed: true,
            machine: Some(HOST_MACHINE),
            retired: None,
            format_status: None,
            branch_heads: Some(("s/p", &heads)),
            file: Some(FileCheck::Read {
                project: "s/p",
                branch: "main",
                path: "/a.txt",
                expected_text: Some("before commit upload\n"),
            }),
            mount: MountCheck::Host {
                project: "s/p",
                from_branch: "main",
                verify_path: Some("/a.txt"),
                verify_text: Some("before commit upload\n"),
            },
            leftovers: Some(LeftoverScope {
                other_root: None,
                doctor: DoctorCheck::All,
            }),
        },
    );

    remove_home(&home);
    let _ = std::fs::remove_dir_all(&source);
}

#[test]
fn backup_restore_new_and_overwrite_stopped_before_at_and_after_commit() {
    let (Ok(endpoint), Ok(bucket), Ok(access), Ok(secret)) = (
        std::env::var("LAYERFS_REMOTE_ENDPOINT"),
        std::env::var("LAYERFS_REMOTE_BUCKET"),
        std::env::var("LAYERFS_REMOTE_ACCESS_KEY"),
        std::env::var("LAYERFS_REMOTE_SECRET_KEY"),
    ) else {
        eprintln!("NOT_RUN: LAYERFS_REMOTE_ENDPOINT / LAYERFS_REMOTE_BUCKET unset");
        return;
    };
    #[cfg(target_os = "linux")]
    if layerfs_home::lock::flock::euid() != 0 {
        eprintln!("NOT_RUN: backup.restore install requires uid 0 on Linux (run as root)");
        return;
    }
    let home = tempdir("restore-stop-home");
    let source = tempdir("restore-stop-src");
    std::fs::write(source.join("a.txt"), b"restorable bytes\n").unwrap();
    std::fs::write(source.join("noise.bin"), noise(32 << 20)).unwrap();

    call(&home, &["store", "create", "s"]);
    let url = format!("{endpoint}/{bucket}/restore-stop-{}", std::process::id());
    let connected = run_with_stdin(
        &mut layerfs(
            &home,
            &[
                "backup",
                "connect",
                "b",
                &url,
                "--access-key",
                &access,
                "--key-stdin",
            ],
        ),
        secret.as_bytes(),
    );
    assert!(connected.status.success(), "{}", text(&connected.stderr));
    call(&home, &["project", "init", "s/p", source.to_str().unwrap()]);
    let heads = branch_heads(&home, "s/p");
    call(&home, &["backup", "create", "s", "b"]);

    // 1. New Store before commit (`download`): SIGKILL + SIGTERM
    let (mut child, _rx, _seen) =
        spawn_backup_until_phase(&home, &["backup", "restore", "b", "s", "fresh"], "download");
    child.0.kill().unwrap();
    assert_eq!(child.0.wait().unwrap().signal(), Some(9));
    assert!(!paths::store_file(&home, "fresh").exists());

    let (mut child, rx, seen) =
        spawn_backup_until_phase(&home, &["backup", "restore", "b", "s", "fresh"], "download");
    kill(Pid::from_raw(child.0.id() as i32), Signal::SIGTERM).unwrap();
    let st = child.0.wait().unwrap();
    assert_eq!(st.code(), Some(130), "{st:?}");
    let refusal = last_stderr_json(&rx, seen);
    assert_eq!(refusal.get_text("error"), Some("Stopped"), "{refusal:?}");
    assert_eq!(
        refusal.get("detail").and_then(|d| d.get("committed")),
        Some(&SdkValue::Bool(false))
    );
    assert!(!paths::store_file(&home, "fresh").exists());

    // 2. New Store at commit (`install` link held on home.lock): SIGKILL
    let home_lock = home.join("layerfs.lock");
    let (mut child, rx, mut seen) =
        spawn_backup_until_phase(&home, &["backup", "restore", "b", "s", "fresh"], "download");
    let held = layerfs_home::lock::entity::take(&home_lock, WAIT, "new restore install").unwrap();
    wait_rx_phase(&rx, "install", &mut seen);
    assert!(
        child.0.try_wait().unwrap().is_none(),
        "new restore exited before install lock"
    );
    child.0.kill().unwrap();
    assert_eq!(child.0.wait().unwrap().signal(), Some(9));
    drop(held);
    assert!(!paths::store_file(&home, "fresh").exists());

    // 3. New Store after commit (`record rebuild` held on store/fresh/lock): SIGKILL -> usable & settles
    let fresh_dir = paths::store_dir(&home, "fresh");
    layerfs_home::disk::private_dir(&fresh_dir).unwrap();
    let fresh_lock = fresh_dir.join("lock");
    let held =
        layerfs_home::lock::entity::take(&fresh_lock, WAIT, "new restore post-commit").unwrap();
    let (mut child, _rx, _seen) =
        spawn_backup_until_phase(&home, &["backup", "restore", "b", "s", "fresh"], "install");
    let deadline = Instant::now() + WAIT;
    while !(paths::store_file(&home, "fresh").is_file()
        && paths::store_record(&home, "fresh").is_file())
    {
        if let Some(st) = child.0.try_wait().unwrap() {
            panic!("new restore ended before post-commit lock wait: {st}");
        }
        assert!(Instant::now() < deadline, "fresh Store never linked");
        std::thread::sleep(Duration::from_millis(20));
    }
    child.0.kill().unwrap();
    assert_eq!(child.0.wait().unwrap().signal(), Some(9));
    drop(held);
    assert_settled_invariants(
        &home,
        "fresh",
        &SettledExpect {
            call: "backup.restore",
            phase: Some("install"),
            committed: true,
            machine: Some(HOST_MACHINE),
            retired: None,
            format_status: None,
            branch_heads: Some(("fresh/p", &heads)),
            file: Some(FileCheck::Read {
                project: "fresh/p",
                branch: "main",
                path: "/a.txt",
                expected_text: Some("restorable bytes\n"),
            }),
            mount: MountCheck::Host {
                project: "fresh/p",
                from_branch: "main",
                verify_path: Some("/a.txt"),
                verify_text: Some("restorable bytes\n"),
            },
            leftovers: None,
        },
    );
    call(&home, &["backup", "restore", "b", "s", "fresh"]);
    assert_settled_invariants(
        &home,
        "fresh",
        &SettledExpect {
            call: "backup.restore",
            phase: None,
            committed: true,
            machine: Some(HOST_MACHINE),
            retired: None,
            format_status: None,
            branch_heads: Some(("fresh/p", &heads)),
            file: Some(FileCheck::Read {
                project: "fresh/p",
                branch: "main",
                path: "/a.txt",
                expected_text: Some("restorable bytes\n"),
            }),
            mount: MountCheck::Host {
                project: "fresh/p",
                from_branch: "main",
                verify_path: Some("/a.txt"),
                verify_text: Some("restorable bytes\n"),
            },
            leftovers: Some(LeftoverScope {
                other_root: None,
                doctor: DoctorCheck::All,
            }),
        },
    );

    // 4. Overwrite restore before commit (`download`): SIGKILL
    let (mut child, _rx, _seen) =
        spawn_backup_until_phase(&home, &["backup", "restore", "b", "s", "s"], "download");
    child.0.kill().unwrap();
    assert_eq!(child.0.wait().unwrap().signal(), Some(9));
    assert_settled_invariants(
        &home,
        "s",
        &SettledExpect {
            call: "backup.restore",
            phase: Some("download"),
            committed: false,
            machine: Some(HOST_MACHINE),
            retired: None,
            format_status: None,
            branch_heads: Some(("s/p", &heads)),
            file: Some(FileCheck::Read {
                project: "s/p",
                branch: "main",
                path: "/a.txt",
                expected_text: Some("restorable bytes\n"),
            }),
            mount: MountCheck::Host {
                project: "s/p",
                from_branch: "main",
                verify_path: Some("/a.txt"),
                verify_text: Some("restorable bytes\n"),
            },
            leftovers: None,
        },
    );

    // 5. Overwrite restore at commit (`install` rename held by store/s/lock): SIGKILL
    let s_lock = paths::store_dir(&home, "s").join("lock");
    let (mut child, _rx, _seen) =
        spawn_backup_until_phase(&home, &["backup", "restore", "b", "s", "s"], "install");
    let held =
        layerfs_home::lock::entity::take(&s_lock, WAIT, "overwrite restore install").unwrap();
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(st) = child.0.try_wait().unwrap() {
            panic!("overwrite restore ended before commit lock: {st}");
        }
        if let Ok(lock_file) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&home_lock)
        {
            if !layerfs_home::lock::flock::try_lock(&lock_file, true).unwrap_or(true) {
                break;
            }
            layerfs_home::lock::flock::unlock(&lock_file);
        }
        assert!(
            Instant::now() < deadline,
            "overwrite restore never reached install lock"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    child.0.kill().unwrap();
    assert_eq!(child.0.wait().unwrap().signal(), Some(9));
    drop(held);
    assert_settled_invariants(
        &home,
        "s",
        &SettledExpect {
            call: "backup.restore",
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
                expected_text: Some("restorable bytes\n"),
            }),
            mount: MountCheck::Host {
                project: "s/p",
                from_branch: "main",
                verify_path: Some("/a.txt"),
                verify_text: Some("restorable bytes\n"),
            },
            leftovers: None,
        },
    );
    call(&home, &["backup", "restore", "b", "s", "s"]);
    assert_settled_invariants(
        &home,
        "s",
        &SettledExpect {
            call: "backup.restore",
            phase: None,
            committed: true,
            machine: Some(HOST_MACHINE),
            retired: None,
            format_status: None,
            branch_heads: Some(("s/p", &heads)),
            file: Some(FileCheck::Read {
                project: "s/p",
                branch: "main",
                path: "/a.txt",
                expected_text: Some("restorable bytes\n"),
            }),
            mount: MountCheck::Host {
                project: "s/p",
                from_branch: "main",
                verify_path: Some("/a.txt"),
                verify_text: Some("restorable bytes\n"),
            },
            leftovers: Some(LeftoverScope {
                other_root: None,
                doctor: DoctorCheck::All,
            }),
        },
    );

    remove_home(&home);
    let _ = std::fs::remove_dir_all(&source);
}
