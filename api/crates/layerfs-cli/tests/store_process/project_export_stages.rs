//! `project.export` stopped at every stage (stopfix E1 for export, rule S1):
//! `prepare` (before any staging: parked at the Store's lock, which the
//! test holds), `export` (mid-stream) and `finalize`, whose commit point is
//! the staging folder's one rename onto the destination. Each case checks
//! the destination is either absent or complete, nothing of the export is
//! left beside it or in the Store's tracking folder once the next export ran,
//! and the Store stays `ready`.
#![cfg(target_os = "linux")]
use crate::common;
use common::{layerfs, run, tempdir, text, LAYERFS};
use layerfs_home::disk::paths;
use layerfs_home::json;
use layerfs_protocol::sdk::SdkValue;
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use std::io::{BufRead, Read};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(60);
const BIG: usize = 16 << 20;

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
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

/// A Store `s` with project `s/p`: `a.txt` and a 16 MiB `big.bin`.
fn setup(tag: &str) -> (PathBuf, PathBuf, Vec<u8>) {
    let home = tempdir(&format!("exp-{tag}-home"));
    let scratch = tempdir(&format!("exp-{tag}-scratch"));
    let src = scratch.join("src");
    std::fs::create_dir_all(&src).unwrap();
    let big = noise(BIG);
    std::fs::write(src.join("a.txt"), b"export stages\n").unwrap();
    std::fs::write(src.join("big.bin"), &big).unwrap();
    call(&home, &["home", "init"]);
    call(&home, &["store", "create", "s"]);
    call(&home, &["project", "init", "s/p", src.to_str().unwrap()]);
    (home, scratch, big)
}

/// `layerfs project export s/p <dest>` with JSON progress lines, its stderr
/// lines on a channel.
fn spawn_export(home: &Path, dest: &Path) -> (Reaped, mpsc::Receiver<String>) {
    let mut child = Reaped(
        Command::new(LAYERFS)
            .args(["project", "export", "s/p", dest.to_str().unwrap()])
            .args(["--json", "--progress", "--detail"])
            .env("LAYERFS_ROOT", crate::root::root_of(home))
            .env("LAYERFS_PROGRESS_JSON", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn layerfs project export"),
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
    (child, rx)
}

/// Waits for the first progress line `matches` accepts.
fn wait_event(
    rx: &mpsc::Receiver<String>,
    seen: &mut Vec<String>,
    matches: impl Fn(&SdkValue) -> bool,
) {
    let deadline = Instant::now() + WAIT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let line = rx
            .recv_timeout(left)
            .unwrap_or_else(|_| panic!("no matching event: {seen:?}"));
        let hit = json::parse(&line).ok().is_some_and(|ev| matches(&ev));
        seen.push(line);
        if hit {
            return;
        }
    }
}

fn phase_is(phase: &'static str) -> impl Fn(&SdkValue) -> bool {
    move |ev| ev.get_text("phase") == Some(phase)
}

/// A bounded wait for the child's exit (stopfix E3).
fn wait_exit(child: &mut Reaped) -> ExitStatus {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            return status;
        }
        assert!(Instant::now() < deadline, "the export did not exit");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn last_refusal(rx: &mpsc::Receiver<String>, mut seen: Vec<String>) -> SdkValue {
    while let Ok(line) = rx.recv_timeout(Duration::from_secs(5)) {
        seen.push(line);
    }
    let line = seen
        .iter()
        .map(|l| l.trim())
        .rfind(|l| l.starts_with('{') && l.contains("\"error\""))
        .unwrap_or_else(|| panic!("no JSON refusal on stderr: {seen:?}"));
    json::parse(line).unwrap()
}

fn stdout_of(child: &mut Reaped) -> String {
    let mut out = String::new();
    if let Some(mut pipe) = child.0.stdout.take() {
        pipe.read_to_string(&mut out).unwrap();
    }
    out
}

fn store_lock(home: &Path) -> PathBuf {
    paths::store_dir(home, "s").join("lock")
}

/// Waits until process `pid` has the Store's lock file open: with the test
/// holding that lock, the export is parked at it, before its lease, its
/// tracking file or its staging folder.
fn wait_parked_at(pid: u32, lock: &Path, child: &mut Reaped) {
    let lock = std::fs::canonicalize(lock).unwrap();
    let deadline = Instant::now() + WAIT;
    loop {
        let fds = std::fs::read_dir(format!("/proc/{pid}/fd"));
        let open = fds
            .into_iter()
            .flatten()
            .flatten()
            .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|target| target == lock));
        if open {
            return;
        }
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "the export ended before it reached the Store lock"
        );
        assert!(
            Instant::now() < deadline,
            "the export never waited on the lock"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn staging_left(parent: &Path) -> Vec<String> {
    std::fs::read_dir(parent)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".layerfs-export-"))
        .collect()
}

fn tracking_left(home: &Path) -> Vec<String> {
    match std::fs::read_dir(paths::store_dir(home, "s").join("export-staging")) {
        Ok(entries) => entries
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// `dest` holds the whole export.
fn assert_complete(dest: &Path, big: &[u8]) {
    assert_eq!(
        std::fs::read(dest.join("a.txt")).unwrap(),
        b"export stages\n"
    );
    assert!(std::fs::read(dest.join("big.bin")).unwrap() == big);
    assert_eq!(std::fs::read_dir(dest).unwrap().count(), 2);
}

/// The next export succeeds and sweeps whatever a killed one left: no
/// staging folder beside either destination, no tracking file, a ready Store.
fn assert_next_export_cleans(home: &Path, scratch: &Path, big: &[u8]) {
    let next = scratch.join("next");
    let _ = std::fs::remove_dir_all(&next);
    let out = call(home, &["project", "export", "s/p", next.to_str().unwrap()]);
    assert_eq!(out.get_int("file_count"), Some(2), "{out:?}");
    assert_complete(&next, big);
    assert!(
        staging_left(scratch).is_empty(),
        "{:?}",
        staging_left(scratch)
    );
    assert!(tracking_left(home).is_empty(), "{:?}", tracking_left(home));
    assert_eq!(
        call(home, &["store", "get", "s"]).get_text("state"),
        Some("ready")
    );
    std::fs::remove_dir_all(&next).unwrap();
}

fn cleanup(home: PathBuf, scratch: PathBuf) {
    common::remove_home(&home);
    let _ = std::fs::remove_dir_all(scratch);
}

/// `prepare`: SIGKILL while the export waits for the Store's lock leaves
/// nothing; SIGINT there answers `Stopped { phase: "prepare", committed:
/// false }` once the lock is free, exit 130, before any staging exists.
#[test]
fn project_export_stopped_in_prepare() {
    let (home, scratch, big) = setup("prepare");
    let lock = store_lock(&home);

    let dest = scratch.join("killed");
    let held = layerfs_home::lock::entity::take(&lock, WAIT, "park export").unwrap();
    let (mut child, _rx) = spawn_export(&home, &dest);
    let pid = child.0.id();
    wait_parked_at(pid, &lock, &mut child);
    child.0.kill().unwrap();
    assert_eq!(wait_exit(&mut child).signal(), Some(9));
    drop(held);
    assert!(!dest.exists());
    assert!(
        staging_left(&scratch).is_empty(),
        "{:?}",
        staging_left(&scratch)
    );
    assert_next_export_cleans(&home, &scratch, &big);

    let dest = scratch.join("stopped");
    let held = layerfs_home::lock::entity::take(&lock, WAIT, "park export").unwrap();
    let (mut child, rx) = spawn_export(&home, &dest);
    let pid = child.0.id();
    wait_parked_at(pid, &lock, &mut child);
    // the lock goes only once the export has taken its signal and asked its
    // stop, so its lock wait cannot take the freed lock first (N6)
    crate::common::signal_taken(&mut child.0, Signal::SIGINT);
    drop(held);
    let status = wait_exit(&mut child);
    assert_eq!(status.code(), Some(130), "{status:?}");
    let refusal = last_refusal(&rx, Vec::new());
    assert_eq!(refusal.get_text("error"), Some("Stopped"), "{refusal:?}");
    let detail = refusal.get("detail").cloned().unwrap_or(SdkValue::Null);
    assert_eq!(detail.get_text("phase"), Some("prepare"), "{refusal:?}");
    assert_eq!(detail.get("committed"), Some(&SdkValue::Bool(false)));
    assert!(!dest.exists());
    assert!(
        staging_left(&scratch).is_empty(),
        "{:?}",
        staging_left(&scratch)
    );
    assert_next_export_cleans(&home, &scratch, &big);
    cleanup(home, scratch);
}

/// `export`: SIGINT mid-stream answers `Stopped { phase: "export",
/// committed: false }`, exit 130, and the cooperative stop removes its own
/// staging folder and tracking file at once.
#[test]
fn project_export_sigint_mid_stream_removes_its_staging() {
    let (home, scratch, big) = setup("stream");
    let dest = scratch.join("stopped");
    let (mut child, rx) = spawn_export(&home, &dest);
    let mut seen = Vec::new();
    wait_event(&rx, &mut seen, phase_is("export"));
    kill(Pid::from_raw(child.0.id() as i32), Signal::SIGINT).unwrap();
    let status = wait_exit(&mut child);
    assert_eq!(status.code(), Some(130), "{status:?}");
    let refusal = last_refusal(&rx, seen);
    assert_eq!(refusal.get_text("error"), Some("Stopped"), "{refusal:?}");
    let detail = refusal.get("detail").cloned().unwrap_or(SdkValue::Null);
    assert_eq!(detail.get_text("phase"), Some("export"), "{refusal:?}");
    assert_eq!(detail.get("committed"), Some(&SdkValue::Bool(false)));
    assert!(!dest.exists());
    assert!(
        staging_left(&scratch).is_empty(),
        "{:?}",
        staging_left(&scratch)
    );
    assert!(
        tracking_left(&home).is_empty(),
        "{:?}",
        tracking_left(&home)
    );
    assert_next_export_cleans(&home, &scratch, &big);
    cleanup(home, scratch);
}

/// `finalize`, at the commit point: SIGKILL on the last `export` event
/// (`done == total`, the staging folder complete, its rename next) leaves
/// the destination either absent or complete, never partial; the next
/// export sweeps any staging left.
#[test]
fn project_export_sigkill_at_the_commit_point_is_all_or_nothing() {
    let (home, scratch, big) = setup("commit");
    let dest = scratch.join("killed");
    let (mut child, rx) = spawn_export(&home, &dest);
    let mut seen = Vec::new();
    wait_event(&rx, &mut seen, |ev| {
        ev.get_text("phase") == Some("export")
            && ev.get_int("done").is_some_and(|done| done > 0)
            && ev.get_int("done") == ev.get_int("total")
    });
    let _ = child.0.kill();
    let status = wait_exit(&mut child);
    assert!(
        status.signal() == Some(9) || status.code() == Some(0),
        "{status:?}"
    );
    if dest.exists() {
        assert_complete(&dest, &big);
    }
    assert_next_export_cleans(&home, &scratch, &big);
    cleanup(home, scratch);
}

/// `finalize`, after the commit point: a SIGKILL on the `finalize` event
/// finds the destination complete and nothing left; a SIGINT there no
/// longer stops anything (rule S2): the answer is the result, exit 0.
#[test]
fn project_export_stopped_after_finalize_keeps_the_export() {
    let (home, scratch, big) = setup("after");

    let dest = scratch.join("killed");
    let (mut child, rx) = spawn_export(&home, &dest);
    let mut seen = Vec::new();
    wait_event(&rx, &mut seen, phase_is("finalize"));
    let _ = child.0.kill();
    let status = wait_exit(&mut child);
    assert!(
        status.signal() == Some(9) || status.code() == Some(0),
        "{status:?}"
    );
    assert_complete(&dest, &big);
    assert!(
        staging_left(&scratch).is_empty(),
        "{:?}",
        staging_left(&scratch)
    );
    assert!(
        tracking_left(&home).is_empty(),
        "{:?}",
        tracking_left(&home)
    );

    let dest = scratch.join("signalled");
    let (mut child, rx) = spawn_export(&home, &dest);
    let mut seen = Vec::new();
    wait_event(&rx, &mut seen, phase_is("finalize"));
    kill(Pid::from_raw(child.0.id() as i32), Signal::SIGINT).unwrap();
    let status = wait_exit(&mut child);
    assert_eq!(status.code(), Some(0), "{status:?}: {seen:?}");
    let answer = json::parse(stdout_of(&mut child).trim()).unwrap();
    assert_eq!(answer.get_int("file_count"), Some(2), "{answer:?}");
    assert_complete(&dest, &big);
    assert_next_export_cleans(&home, &scratch, &big);
    cleanup(home, scratch);
}

/// A refused export of 100 folders in each other, in a process that may
/// open 64 files: its clean-up needs no open file for each folder.
#[test]
fn a_refused_export_of_deep_folders_leaves_nothing() {
    let home = tempdir("exp-deep-home");
    let scratch = tempdir("exp-deep-scratch");
    let (src, deep) = (scratch.join("src"), vec!["d"; 100].join("/"));
    let name = "f".repeat(200);
    std::fs::create_dir_all(src.join(&deep)).unwrap();
    std::fs::write(src.join(&deep).join(&name), b"deep\n").unwrap();
    call(&home, &["home", "init"]);
    call(&home, &["store", "create", "s"]);
    call(&home, &["project", "init", "s/p", src.to_str().unwrap()]);
    // so far down that only the file's path is too long
    let mut far = scratch.join("far");
    while far.join(&deep).join(&name).as_os_str().len() + 33 < 4096 {
        far.push("p".repeat(100));
    }
    std::fs::create_dir_all(&far).unwrap();
    let out = run(Command::new("sh")
        .args(["-c", "ulimit -n 64; exec \"$0\" project export s/p \"$1\""])
        .args([Path::new(LAYERFS), &far.join("out")])
        .env("LAYERFS_ROOT", crate::root::root_of(&home)));
    let told = text(&out.stderr);
    assert!(told.contains("File name too long"), "{told}");
    assert!(staging_left(&far).is_empty(), "{:?}", staging_left(&far));
    // one folder up the file's path fits, but not below a name of 200 bytes
    let near = far.parent().unwrap();
    let long = near.join("n".repeat(200));
    let words =
        |dest: &Path| ["project", "export", "s/p", dest.to_str().unwrap()].map(String::from);
    let out = run(&mut layerfs(
        &home,
        &words(&long).each_ref().map(String::as_str),
    ));
    let told = text(&out.stderr);
    assert!(told.contains("File name too long"), "{told}");
    assert!(!long.exists() && staging_left(near).is_empty());
    call(
        &home,
        &words(&near.join("out")).each_ref().map(String::as_str),
    );
    let file = near.join("out").join(&deep).join(&name);
    assert_eq!(std::fs::read(file).unwrap(), b"deep\n");

    // The staging folder itself just fits. Even a trailing slash would
    // make its path too long to list during cleanup (#2031).
    let limit = 4095 - "/.layerfs-export-0000000000000000".len();
    let mut edge = far.clone();
    while edge.as_os_str().len() + 200 < limit {
        edge.push("p".repeat(100));
    }
    edge.push("q".repeat(limit - edge.as_os_str().len() - 1));
    std::fs::create_dir_all(&edge).unwrap();
    let keep = edge.join("keep");
    std::fs::write(&keep, b"untouched").unwrap();
    let dest = edge.join("out");
    let out = run(&mut layerfs(
        &home,
        &words(&dest).each_ref().map(String::as_str),
    ));
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("File name too long"));
    assert!(!dest.exists());
    assert!(staging_left(&edge).is_empty(), "{:?}", staging_left(&edge));
    assert_eq!(std::fs::read(keep).unwrap(), b"untouched");
    assert!(tracking_left(&home).is_empty());

    // one file is not below the destination: only its own path counts
    let one = far.join("q".repeat(80));
    std::fs::create_dir(&one).unwrap();
    let (one, path) = (one.join("n".repeat(200)), format!("/{deep}/{name}"));
    let mut words = words(&one).to_vec();
    words.extend(["--path".into(), path]);
    call(&home, &words.iter().map(String::as_str).collect::<Vec<_>>());
    assert_eq!(std::fs::read(one).unwrap(), b"deep\n");
    assert!(
        tracking_left(&home).is_empty(),
        "{:?}",
        tracking_left(&home)
    );
    cleanup(home, scratch);
}
