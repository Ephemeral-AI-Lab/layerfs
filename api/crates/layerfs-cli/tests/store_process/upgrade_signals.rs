//! OS signals and crash recovery during `layerfs store upgrade`:
//! stoppable calls block `SIGINT` and `SIGTERM` and translate the first into
//! the call's per-call stop request (`Stopped` with `{ phase, committed, where }`,
//! exit 130); a second signal before the answer is written in full (the
//! call running, its close, or its answer's write blocked) exits at once
//! with 3, the outcome unknown (owner decision I2); once the answer is
//! written a second signal changes nothing.
//! Non-stoppable calls keep the OS default.
//!
//! The tests marked INTEGRATION need the store upgrade engine and control
//! halves (#804 W1, W2) and the frozen fixture
//! `fixtures/store-formats/sqlite/v4`; on a build without them they say
//! NOT_RUN and pass.
use crate::common;
use crate::invariants::{
    assert_settled_invariants, DoctorCheck, FileCheck, LeftoverScope, MountCheck, SettledExpect,
};
use common::{layerfs, tempdir, text, LAYERFS};
use layerfs_home::json;
use layerfs_home::names::HOST_MACHINE;
use layerfs_protocol::sdk::SdkValue;
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// `O_NONBLOCK`, whose value differs between the supported platforms.
#[cfg(target_os = "linux")]
const O_NONBLOCK: i32 = 0o4000;
#[cfg(target_os = "macos")]
const O_NONBLOCK: i32 = 0x4;

/// A run that outlasts this is a hang.
const DEADLINE: Duration = Duration::from_secs(60);

/// A pipe (a fifo) that is full: the child's first write to it waits until
/// the test reads. Returns the child's end and the test's reading end.
fn full_pipe(tag: &str) -> (Stdio, File) {
    let dir = tempdir(&format!("signals-fifo-{tag}"));
    let path = dir.join("pipe");
    assert!(Command::new("mkfifo")
        .arg(&path)
        .status()
        .unwrap()
        .success());
    let reader = OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK)
        .open(&path)
        .unwrap();
    let mut filler = OpenOptions::new()
        .write(true)
        .custom_flags(O_NONBLOCK)
        .open(&path)
        .unwrap();
    let child = OpenOptions::new().write(true).open(&path).unwrap();
    let block = [b' '; 512];
    loop {
        match filler.write(&block) {
            Ok(_) => continue,
            Err(error) if error.kind() == ErrorKind::WouldBlock => break,
            Err(error) => panic!("filling the pipe: {error}"),
        }
    }
    // a 1-byte write fills what a 512-byte one could not
    while filler.write(b" ").is_ok() {}
    drop(filler);
    std::fs::remove_dir_all(dir).unwrap();
    (Stdio::from(child), reader)
}

/// Reads `reader` to its end (the child's exit closes the last writer),
/// then the child's status.
fn drain(mut reader: File, mut child: Child) -> (ExitStatus, Vec<u8>) {
    let until = Instant::now() + DEADLINE;
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 65536];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => {
                if let Some(status) = child.try_wait().unwrap() {
                    return (status, bytes);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(n) => bytes.extend_from_slice(&buffer[..n]),
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                if let Some(status) = child.try_wait().unwrap() {
                    return (status, bytes);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("reading the pipe: {error}"),
        }
        if Instant::now() > until {
            let _ = child.kill();
            panic!("layerfs did not end within {DEADLINE:?}");
        }
    }
}

fn last_json(bytes: &[u8]) -> SdkValue {
    let text = text(bytes);
    let line = text
        .lines()
        .map(str::trim)
        .rfind(|line| line.starts_with('{'))
        .unwrap_or_else(|| panic!("no JSON line in {text:?}"));
    json::parse(line).unwrap()
}

fn signal(child: &Child, which: Signal) {
    kill(Pid::from_raw(child.id() as i32), which).unwrap();
}

/// Whether `SIGINT` and `SIGTERM` are no longer queued on `pid` (its signal
/// thread has consumed them).
fn signals_drained(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) else {
            return false;
        };
        let watch = (1u64 << (Signal::SIGINT as u32 - 1)) | (1u64 << (Signal::SIGTERM as u32 - 1));
        let mut seen = 0u8;
        for line in status.lines() {
            let Some(hex) = line
                .strip_prefix("SigPnd:")
                .or_else(|| line.strip_prefix("ShdPnd:"))
            else {
                continue;
            };
            let Ok(mask) = u64::from_str_radix(hex.trim(), 16) else {
                return false;
            };
            if mask & watch != 0 {
                return false;
            }
            seen += 1;
        }
        seen == 2
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        true
    }
}

fn wait_signals(child: &mut Child) {
    let pid = child.id();
    wait_held(child, 2, || signals_drained(pid));
}

/// The number of threads of process `pid`.
fn threads(pid: u32) -> usize {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_dir(format!("/proc/{pid}/task")).map_or(0, |dir| dir.count())
    }
    #[cfg(target_os = "macos")]
    {
        let out = Command::new("ps")
            .args(["-M", "-p", &pid.to_string()])
            .output()
            .unwrap();
        text(&out.stdout).lines().count().saturating_sub(1)
    }
}

/// The CPU time process `pid` has used so far, as the system writes it.
fn cpu(pid: u32) -> String {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        // utime and stime, after the parenthesized command name
        let rest = stat.rsplit_once(')').map_or("", |(_, rest)| rest);
        rest.split_whitespace()
            .skip(11)
            .take(2)
            .collect::<Vec<_>>()
            .join(" ")
    }
    #[cfg(target_os = "macos")]
    {
        let out = Command::new("ps")
            .args(["-o", "time=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        text(&out.stdout).trim().to_owned()
    }
}

/// Waits until `child` is held: `ready()` holds, it has at least
/// `min_threads` threads, and its CPU time stayed the same over four
/// samples 50 ms apart. Panics past the deadline or when it ended.
fn wait_held(child: &mut Child, min_threads: usize, ready: impl Fn() -> bool) {
    let until = Instant::now() + DEADLINE;
    let mut last = String::new();
    let mut steady = 0;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("layerfs ended before it was held: {status:?}");
        }
        assert!(
            Instant::now() < until,
            "layerfs was not held within {DEADLINE:?} (threads {}, cpu {last})",
            threads(child.id())
        );
        let now = cpu(child.id());
        if ready() && threads(child.id()) >= min_threads && now == last {
            steady += 1;
            if steady == 3 {
                return;
            }
        } else {
            steady = 0;
        }
        last = now;
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Removes the folder `home` was named in, and `home` with it.
fn removed(home: &Path) {
    common::remove_home(home);
    std::fs::remove_dir(home.parent().unwrap()).unwrap();
}

/// Holds `layerfs <words>` at its write of a refusal to a full standard
/// error (a home that does not exist and that the call creates), then
/// sends `signals`. The home comes back too, for [`removed`].
fn held(
    tag: &str,
    words: &[&str],
    min_threads: usize,
    signals: &[Signal],
) -> (Child, File, PathBuf) {
    let home = tempdir(tag).join("missing");
    // the first run of a fresh binary waits on the system's check of it
    let _ = common::run(&mut layerfs(&home, &["--version"]));
    let (stderr, reader) = full_pipe(tag);
    let mut child = layerfs(&home, words)
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()
        .unwrap();
    // past dispatch (the call made the home) and blocked in the write
    wait_held(&mut child, min_threads, || home.exists());
    for which in signals {
        signal(&child, *which);
        std::thread::sleep(Duration::from_millis(100));
    }
    (child, reader, home)
}

#[test]
fn another_call_keeps_the_default_a_signal_ends_it() {
    for (which, tag) in [(Signal::SIGINT, "int"), (Signal::SIGTERM, "term")] {
        let tag = format!("default-get-{tag}");
        let (child, reader, home) = held(&tag, &["store", "get", "shop", "--json"], 1, &[which]);
        let (status, _) = drain(reader, child);
        assert_eq!(status.signal(), Some(which as i32), "{status:?}");
        removed(&home);
    }
}

#[test]
fn stoppable_call_blocks_a_signal_and_after_its_answer_one_changes_nothing() {
    let words = ["store", "upgrade", "shop", "--json"];
    let (mut child, reader, home) = held("answered", &words, 2, &[Signal::SIGINT]);
    wait_signals(&mut child);
    let early = child.try_wait().unwrap();
    let (status, stderr) = drain(reader, child);
    assert!(
        early.is_none(),
        "the signals ended it: {early:?} {}",
        text(&stderr).trim()
    );
    assert_eq!(status.code(), Some(125), "{status:?} {}", text(&stderr));
    let refusal = last_json(&stderr);
    assert_ne!(refusal.get_text("error"), Some("Stopped"), "{refusal:?}");
    assert_ne!(refusal.get_text("error"), Some("Unknown"), "{refusal:?}");
    removed(&home);
}

/// F4: a process still writing its answer (here to a full standard error)
/// ends at a second signal instead of swallowing every signal. Its answer
/// is not written in full, so it exits 3, the outcome unknown (owner
/// decision I2): never 130, which says `Stopped`.
#[test]
fn while_its_answer_is_blocked_a_second_signal_ends_it_unknown() {
    for (which, tag) in [(Signal::SIGINT, "int"), (Signal::SIGTERM, "term")] {
        let words = ["store", "upgrade", "shop", "--json"];
        let tag = format!("answered-twice-{tag}");
        let (mut child, reader, home) = held(&tag, &words, 2, &[which, which]);
        let status = common::ended(&mut child);
        drop(reader);
        assert_eq!(status.code(), Some(3), "{status:?}");
        removed(&home);
    }
}

// ---- INTEGRATION (#804 W1 + W2 and the fixture) ----

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../fixtures/store-formats/sqlite/v4/store.sqlite"
);

/// The fixture's `history_meta.binding_key`: the record must name it, or the
/// Store's open refuses (read once with `sqlite3`; the fixture is frozen, and
/// `stage_stop`'s upgrade cases name the same value).
const BINDING: &str = "5783dd07143509d9d2abeb956d528d528b66fceb4cfc6f54af390e4a3dd38c66";

/// A home with the frozen schema-4 fixture installed as Store `fx` on
/// `native` (the record takes the fixture's binding; each project gets the
/// minimal record a Store call needs). `None`, saying NOT_RUN, when the
/// fixture is missing.
fn fixture_home(tag: &str) -> Option<PathBuf> {
    if !Path::new(FIXTURE).exists() {
        eprintln!("NOT_RUN: {FIXTURE} is missing");
        return None;
    }
    let binding = BINDING;
    let home = tempdir(tag).join("home");
    crate::root::made(&home);
    for words in [&["home", "init"][..], &["store", "create", "fx"]] {
        let out = common::run(&mut layerfs(&home, words));
        assert!(out.status.success(), "{words:?}: {}", text(&out.stderr));
    }
    let store = home.join("store").join("fx");
    let record = std::fs::read_to_string(store.join("record.json")).unwrap();
    let start = record.find(r#""binding":{"hex":""#).unwrap() + r#""binding":{"hex":""#.len();
    let end = start + record[start..].find('"').unwrap();
    let record = format!("{}{binding}{}", &record[..start], &record[end..]);
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(store.join("record.json"), record).unwrap();
    std::fs::set_permissions(
        store.join("record.json"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    std::fs::copy(FIXTURE, store.join("store.sqlite")).unwrap();
    std::fs::set_permissions(
        store.join("store.sqlite"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let projects_dir = store.join("project");
    std::fs::create_dir_all(&projects_dir).unwrap();
    std::fs::set_permissions(&projects_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    for project in ["lib", "web"] {
        let dir = projects_dir.join(project);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(dir.join("record.json"), "{\"v\":1}\n").unwrap();
        std::fs::set_permissions(
            dir.join("record.json"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    }
    Some(home)
}

/// Whether this build has the upgrade (the skeleton refuses "not built yet").
fn built(home: &Path) -> bool {
    let probe = common::run(&mut layerfs(
        home,
        &["store", "get", "fx", "--with", "format"],
    ));
    let built = text(&probe.stdout).contains("\"format\"");
    if !built {
        eprintln!("NOT_RUN: this build has no store upgrade yet");
    }
    built
}

/// A Unix socket the engine's failpoint gate connects to (INTERFACES §1):
/// returns the path and what receives the connection once its readiness
/// line came, each step bounded by the deadline.
fn gate(
    dir: &Path,
) -> (
    PathBuf,
    std::sync::mpsc::Receiver<std::os::unix::net::UnixStream>,
) {
    let path = dir.join("gate.sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let (sent, ready) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let until = Instant::now() + DEADLINE;
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    if Instant::now() > until {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("the gate's accept: {error}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(DEADLINE)).unwrap();
        let mut byte = [0u8; 1];
        // one readiness line
        while matches!(stream.read(&mut byte), Ok(1)) && byte[0] != b'\n' {}
        let _ = sent.send(stream);
    });
    (path, ready)
}

/// `layerfs store upgrade fx` stopped at the engine's failpoint `n` (after
/// its statement `n`), blocked there until it is killed.
fn at_failpoint(home: &Path, tag: &str, n: u32) -> (Child, std::os::unix::net::UnixStream) {
    let dir = tempdir(&format!("gate-{tag}"));
    let (path, ready) = gate(&dir);
    let child = Command::new(LAYERFS)
        .args(["store", "upgrade", "fx", "--json"])
        .env("LAYERFS_ROOT", crate::root::root_of(home))
        .env("LAYERFS_UPGRADE_CRASH_GATE", &path)
        .env("LAYERFS_UPGRADE_CRASH_FAILPOINT", n.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stream = ready.recv_timeout(DEADLINE).unwrap_or_else(|_| {
        panic!("the failpoint gate {n} was not reached (or sent no readiness line) within {DEADLINE:?}")
    });
    // connected: the socket's name is needed no more
    std::fs::remove_dir_all(dir).unwrap();
    (child, stream)
}

fn file_bytes(home: &Path) -> Vec<u8> {
    std::fs::read(home.join("store/fx/store.sqlite")).unwrap()
}

fn held_at_check(home: &Path, stderr: Stdio) -> Child {
    let _ = common::run(&mut layerfs(home, &["--version"]));
    let mut child = layerfs(
        home,
        &["store", "upgrade", "fx", "--json", "--progress", "--detail"],
    )
    .env("LAYERFS_PROGRESS_JSON", "1")
    .stdout(Stdio::null())
    .stderr(stderr)
    .spawn()
    .unwrap();
    wait_held(&mut child, 2, || true);
    child
}

#[test]
fn one_signal_at_check_stops_and_exits_130() {
    for (which, tag) in [(Signal::SIGINT, "int"), (Signal::SIGTERM, "term")] {
        let Some(home) = fixture_home(&format!("stop-{tag}")) else {
            return;
        };
        if !built(&home) {
            return;
        }
        let before = file_bytes(&home);
        let (stderr, reader) = full_pipe(&format!("stop-{tag}"));
        let mut child = held_at_check(&home, stderr);
        signal(&child, which);
        wait_signals(&mut child);
        let (status, stderr) = drain(reader, child);
        let said = text(&stderr);
        assert_eq!(status.code(), Some(130), "{status:?} {said}");
        assert!(said.contains(r#"{"phase":"check""#), "{said}");
        let refusal = last_json(&stderr);
        assert_eq!(refusal.get_text("error"), Some("Stopped"), "{refusal:?}");
        let detail = refusal.get("detail").unwrap();
        assert_eq!(detail.get_text("phase"), Some("check"), "{refusal:?}");
        assert_eq!(
            detail.get("committed"),
            Some(&SdkValue::Bool(false)),
            "{refusal:?}"
        );
        assert_eq!(
            detail.get_text("where"),
            Some(layerfs_home::names::HOST_MACHINE),
            "{refusal:?}"
        );
        assert!(file_bytes(&home) == before, "the file changed");
        assert_settled_invariants(
            &home,
            "fx",
            &SettledExpect {
                call: "store.upgrade",
                phase: Some("check"),
                committed: false,
                machine: Some(HOST_MACHINE),
                retired: None,
                format_status: Some("outdated"),
                branch_heads: None,
                file: Some(FileCheck::NotApplicable(
                    "outdated schema v4 Store before upgrade",
                )),
                mount: MountCheck::NotApplicable("outdated schema v4 Store before upgrade"),
                leftovers: None,
            },
        );
        let out = common::run(&mut layerfs(&home, &["store", "upgrade", "fx", "--json"]));
        assert_eq!(text(&out.stdout).trim(), r#"{"outcome":"upgraded"}"#);
        assert_settled_invariants(
            &home,
            "fx",
            &SettledExpect {
                call: "store.upgrade",
                phase: None,
                committed: true,
                machine: Some(HOST_MACHINE),
                retired: None,
                format_status: Some("current"),
                branch_heads: None,
                file: Some(FileCheck::Read {
                    project: "fx/lib",
                    branch: "main",
                    path: "/include/lib.h",
                    expected_text: None,
                }),
                mount: MountCheck::Host {
                    project: "fx/lib",
                    from_branch: "main",
                    verify_path: Some("/include/lib.h"),
                    verify_text: None,
                },
                leftovers: Some(LeftoverScope {
                    other_root: None,
                    doctor: DoctorCheck::StoreOnly,
                }),
            },
        );
        removed(&home);
    }
}

/// Settles the dead upgrade `op` a kill left: `branch list` takes the
/// Store's lease, which settles it into `last_op` first. A Store the kill
/// left at schema 2 then refuses the open `Unsupported` (`OldStore`, whose
/// fix is the upgrade); one it left upgraded lists its Branches.
fn settle_dead_op(home: &Path, upgraded: bool) {
    let out = common::run(&mut layerfs(
        home,
        &["branch", "list", "fx/lib", "--json", "--detail"],
    ));
    if upgraded {
        assert!(out.status.success(), "{}", text(&out.stderr));
        let listed = json::parse(text(&out.stdout).trim()).unwrap();
        assert!(
            matches!(listed.get("items"), Some(SdkValue::List(items)) if !items.is_empty()),
            "{listed:?}"
        );
        return;
    }
    assert!(!out.status.success(), "{}", text(&out.stdout));
    let err = json::parse(text(&out.stderr).trim()).expect("v2 Store branch.list JSON error");
    assert_eq!(err.get_text("error"), Some("Unsupported"), "{err:?}");
    let detail = err.get("detail").cloned().unwrap_or_default();
    assert_eq!(detail.get_text("code"), Some("OldStore"), "{err:?}");
    assert_eq!(
        err.get_text("fix"),
        Some("layerfs store upgrade fx"),
        "{err:?}"
    );
}

#[test]
fn a_second_signal_exits_at_once_without_answering_and_next_upgrade_converges() {
    for (which, tag) in [(Signal::SIGINT, "int"), (Signal::SIGTERM, "term")] {
        let Some(home) = fixture_home(&format!("second-{tag}")) else {
            return;
        };
        if !built(&home) {
            return;
        }
        let (mut child, _gate) = at_failpoint(&home, &format!("second-{tag}"), 1);
        signal(&child, which);
        wait_signals(&mut child);
        assert!(child.try_wait().unwrap().is_none(), "one signal ended it");
        let sent = Instant::now();
        signal(&child, which);
        let out = common::finish(child);
        assert!(sent.elapsed() < Duration::from_secs(5), "not at once");
        assert_eq!(out.status.code(), Some(3), "{out:?}");
        assert!(text(&out.stderr).trim().is_empty(), "{out:?}");
        settle_dead_op(&home, false);
        assert_settled_invariants(
            &home,
            "fx",
            &SettledExpect {
                call: "store.upgrade",
                phase: Some("check"),
                committed: false,
                machine: Some(HOST_MACHINE),
                retired: None,
                format_status: Some("outdated"),
                branch_heads: None,
                file: Some(FileCheck::NotApplicable(
                    "outdated schema v4 Store before upgrade",
                )),
                mount: MountCheck::NotApplicable("outdated schema v4 Store before upgrade"),
                leftovers: None,
            },
        );
        let next = common::run(&mut layerfs(&home, &["store", "upgrade", "fx", "--json"]));
        assert_eq!(
            text(&next.stdout).trim(),
            r#"{"outcome":"upgraded"}"#,
            "{}",
            text(&next.stderr)
        );
        assert_settled_invariants(
            &home,
            "fx",
            &SettledExpect {
                call: "store.upgrade",
                phase: None,
                committed: true,
                machine: Some(HOST_MACHINE),
                retired: None,
                format_status: Some("current"),
                branch_heads: None,
                file: Some(FileCheck::Read {
                    project: "fx/lib",
                    branch: "main",
                    path: "/include/lib.h",
                    expected_text: None,
                }),
                mount: MountCheck::Host {
                    project: "fx/lib",
                    from_branch: "main",
                    verify_path: Some("/include/lib.h"),
                    verify_text: None,
                },
                leftovers: Some(LeftoverScope {
                    other_root: None,
                    doctor: DoctorCheck::StoreOnly,
                }),
            },
        );
        removed(&home);
    }
}

/// INTEGRATION. A killed command (SIGKILL at the failpoint) leaves the Store
/// wholly old; the next `store upgrade` adopts and converges, and a third
/// answers `current`.
#[test]
fn a_killed_command_is_adopted_by_the_next_upgrade() {
    let Some(home) = fixture_home("killed") else {
        return;
    };
    if !built(&home) {
        return;
    }
    let (mut child, _gate) = at_failpoint(&home, "killed", 1);
    child.kill().unwrap();
    common::ended(&mut child);
    settle_dead_op(&home, false);
    assert_settled_invariants(
        &home,
        "fx",
        &SettledExpect {
            call: "store.upgrade",
            phase: Some("check"),
            committed: false,
            machine: Some(HOST_MACHINE),
            retired: None,
            format_status: Some("outdated"),
            branch_heads: None,
            file: Some(FileCheck::NotApplicable(
                "outdated schema v4 Store before upgrade",
            )),
            mount: MountCheck::NotApplicable("outdated schema v4 Store before upgrade"),
            leftovers: None,
        },
    );
    let next = common::run(&mut layerfs(&home, &["store", "upgrade", "fx", "--json"]));
    assert_eq!(
        text(&next.stdout).trim(),
        r#"{"outcome":"upgraded"}"#,
        "{}",
        text(&next.stderr)
    );
    let again = common::run(&mut layerfs(&home, &["store", "upgrade", "fx", "--json"]));
    assert_eq!(text(&again.stdout).trim(), r#"{"outcome":"current"}"#);
    assert_settled_invariants(
        &home,
        "fx",
        &SettledExpect {
            call: "store.upgrade",
            phase: None,
            committed: true,
            machine: Some(HOST_MACHINE),
            retired: None,
            format_status: Some("current"),
            branch_heads: None,
            file: Some(FileCheck::Read {
                project: "fx/lib",
                branch: "main",
                path: "/include/lib.h",
                expected_text: None,
            }),
            mount: MountCheck::Host {
                project: "fx/lib",
                from_branch: "main",
                verify_path: Some("/include/lib.h"),
                verify_text: None,
            },
            leftovers: Some(LeftoverScope {
                other_root: None,
                doctor: DoctorCheck::StoreOnly,
            }),
        },
    );
    removed(&home);
}

#[test]
fn sigkill_at_convert_rolls_back_and_at_commit_keeps_upgraded() {
    let Some(home) = fixture_home("convert") else {
        return;
    };
    if !built(&home) {
        return;
    }
    let (mut child, _gate) = at_failpoint(&home, "convert", 5);
    child.kill().unwrap();
    common::ended(&mut child);
    settle_dead_op(&home, false);
    assert_settled_invariants(
        &home,
        "fx",
        &SettledExpect {
            call: "store.upgrade",
            phase: Some("convert"),
            committed: false,
            machine: Some(HOST_MACHINE),
            retired: None,
            format_status: Some("outdated"),
            branch_heads: None,
            file: Some(FileCheck::NotApplicable(
                "outdated schema v4 Store before upgrade",
            )),
            mount: MountCheck::NotApplicable("outdated schema v4 Store before upgrade"),
            leftovers: None,
        },
    );
    let next = common::run(&mut layerfs(&home, &["store", "upgrade", "fx", "--json"]));
    assert_eq!(
        text(&next.stdout).trim(),
        r#"{"outcome":"upgraded"}"#,
        "{}",
        text(&next.stderr)
    );
    assert_settled_invariants(
        &home,
        "fx",
        &SettledExpect {
            call: "store.upgrade",
            phase: None,
            committed: true,
            machine: Some(HOST_MACHINE),
            retired: None,
            format_status: Some("current"),
            branch_heads: None,
            file: Some(FileCheck::Read {
                project: "fx/lib",
                branch: "main",
                path: "/include/lib.h",
                expected_text: None,
            }),
            mount: MountCheck::Host {
                project: "fx/lib",
                from_branch: "main",
                verify_path: Some("/include/lib.h"),
                verify_text: None,
            },
            leftovers: Some(LeftoverScope {
                other_root: None,
                doctor: DoctorCheck::StoreOnly,
            }),
        },
    );

    let Some(home_commit) = fixture_home("commit") else {
        return;
    };
    // the v4 fixture's chain is `BEGIN`, step 4 -> 5's ten statements and
    // `COMMIT`: statement 12 is the COMMIT (layerfs-persistence `sqlite_crash`)
    let (mut child, _gate) = at_failpoint(&home_commit, "commit", 12);
    child.kill().unwrap();
    common::ended(&mut child);
    settle_dead_op(&home_commit, true);
    // An upgrade killed after its commit settles as done, never `stopped`
    // (s373 B4): the settle reads the Store's format at the commit point, so
    // no `last_op` is left, as after an upgrade that answered.
    assert_settled_invariants(
        &home_commit,
        "fx",
        &SettledExpect {
            call: "store.upgrade",
            phase: None,
            committed: true,
            machine: Some(HOST_MACHINE),
            retired: None,
            format_status: Some("current"),
            branch_heads: None,
            file: Some(FileCheck::Read {
                project: "fx/lib",
                branch: "main",
                path: "/include/lib.h",
                expected_text: None,
            }),
            mount: MountCheck::Host {
                project: "fx/lib",
                from_branch: "main",
                verify_path: Some("/include/lib.h"),
                verify_text: None,
            },
            leftovers: None,
        },
    );
    let again = common::run(&mut layerfs(
        &home_commit,
        &["store", "upgrade", "fx", "--json"],
    ));
    assert_eq!(text(&again.stdout).trim(), r#"{"outcome":"current"}"#);
    assert_settled_invariants(
        &home_commit,
        "fx",
        &SettledExpect {
            call: "store.upgrade",
            phase: None,
            committed: true,
            machine: Some(HOST_MACHINE),
            retired: None,
            format_status: Some("current"),
            branch_heads: None,
            file: Some(FileCheck::Read {
                project: "fx/lib",
                branch: "main",
                path: "/include/lib.h",
                expected_text: None,
            }),
            mount: MountCheck::Host {
                project: "fx/lib",
                from_branch: "main",
                verify_path: Some("/include/lib.h"),
                verify_text: None,
            },
            leftovers: Some(LeftoverScope {
                other_root: None,
                doctor: DoctorCheck::StoreOnly,
            }),
        },
    );
    removed(&home);
    removed(&home_commit);
}
