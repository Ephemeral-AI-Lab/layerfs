//! AC-01 (§12 crash injection, §9): `kill -9` the **real process** that
//! carries `store.compact`, not a re-execution of this test binary.
//!
//! The in-process matrix (`engine/crates/layerfs-persistence/tests/
//! sqlite_compact_crash.rs`) stops at a failpoint inside the test process, and
//! its `real_process` arm re-executes the *test binary*, so the killed process
//! is still a test child. This test starts the built `layerfs` command with
//! `store compact`, waits through the SQLite engine's Unix-socket gate until
//! that process stands inside the run, and `SIGKILL`s it there. Per #352
//! F-020 no daemon serves Store calls: the caller's process performs the
//! compaction, so this is the process the §9 crash describes. (It is still not
//! a long-lived `layerfs worker` serving a machine's Store.)
//!
//! Every arm reopens the Store through the CLI and asserts the §9 crash state:
//! wholly old at `G` or wholly new at `G + 1`, the exact artifact set, the
//! sidecars a killed session leaves, `store get --with live` (`broken`
//! `unresolved`, its fix the next compaction), the next `store.compact` settling the leftover
//! (an installed `G + 1` answers the recorded `Rebuild` report, F41-1), the
//! retained layer still readable, and a clean `store doctor`. The `G` baseline
//! is the §3 `none` run before the dead pack exists, so the crash arms start
//! from a Store with exactly one wholly dead pack.
//!
//! Linux only: the arm asserts `SIGKILL` delivery through
//! `ExitStatusExt::signal`. A macOS build has no gate in the engine, so the
//! hook is inert there by construction.
#![cfg(target_os = "linux")]
use crate::common;
use crate::invariants::{
    assert_settled_invariants, branch_heads, DoctorCheck, FileCheck, LeftoverScope, MountCheck,
    SettledExpect,
};

use common::{layerfs, remove_home, run, run_with_stdin, tempdir, text, LAYERFS};
use layerfs_home::json;
use layerfs_home::names::HOST_MACHINE;
use layerfs_protocol::sdk::SdkValue;
use std::io::Read;
use std::os::unix::net::UnixListener;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// The engine's gate: a run that reaches the named failpoint connects to this
/// socket and blocks there. Both variables are read by the production
/// `store.compact` path only when the gate is present.
const GATE_ENV: &str = "LAYERFS_COMPACT_CRASH_GATE";
const FAILPOINT_ENV: &str = "LAYERFS_COMPACT_CRASH_FAILPOINT";

/// A short socket path: the sandbox's own root is longer than `SUN_LEN`.
fn gate_socket() -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    PathBuf::from(format!(
        "/tmp/layerfs-g65-gate-{}-{}.sock",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

/// One crash point: the failpoint, whether the rebuild is already installed
/// at `G + 1` (the marker phase is coarse `mark` at every one), and which staged
/// artifacts the kill leaves beside the Store.
#[derive(Clone, Copy, Debug)]
struct Arm {
    failpoint: &'static str,
    installed: bool,
    target: bool,
    visited: bool,
    /// A kill before the seal ends the process with the writer session's WAL
    /// on disk (`-wal`, `-shm`); every later point has closed it.
    live_sidecars: bool,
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
    json::parse(text(&out.stdout).trim()).unwrap_or_else(|error| {
        panic!("{words:?}: {error:?}: {}", text(&out.stdout));
    })
}

/// `store.compact s`, the call whose process the crash arms kill, long form.
fn compact(home: &Path) -> SdkValue {
    call(home, &["store", "compact", "s", "--detail"])
}

fn generations(report: &SdkValue) -> (u64, u64) {
    let before = report
        .get_int("generation_before")
        .expect("generation_before");
    let after = report
        .get_int("generation_after")
        .expect("generation_after");
    (before as u64, after as u64)
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// Kills `store.compact` for real: waits until the process is stopped inside
/// the run at `failpoint`, then `SIGKILL`s it. The gate keeps the wait from
/// being a sleep, and a process that ends early (a refusal) fails the arm with
/// its own stderr.
fn crash_and_kill(home: &Path, failpoint: &'static str) -> u32 {
    let gate = gate_socket();
    let _ = std::fs::remove_file(&gate);
    let listener = UnixListener::bind(&gate).expect("the crash gate socket");
    listener
        .set_nonblocking(true)
        .expect("a nonblocking crash gate");
    let mut child = Command::new(LAYERFS)
        .args(["store", "compact", "s"])
        .env("LAYERFS_ROOT", crate::root::root_of(home))
        .env(GATE_ENV, &gate)
        .env(FAILPOINT_ENV, failpoint)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the real store.compact process");

    let deadline = Instant::now() + Duration::from_secs(60);
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if let Some(status) = child.try_wait().expect("the child's status") {
                    let mut stderr = String::new();
                    if let Some(mut pipe) = child.stderr.take() {
                        let _ = pipe.read_to_string(&mut stderr);
                    }
                    panic!("store.compact ended before the gate ({failpoint}): {status}: {stderr}");
                }
                assert!(
                    Instant::now() < deadline,
                    "store.compact never reached the gate ({failpoint})"
                );
                std::thread::yield_now();
            }
            Err(error) => panic!("crash gate accept: {error}"),
        }
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .expect("a bounded gate read");
    let mut ready = [0u8; 1];
    let mut reader = &stream;
    reader
        .read_exact(&mut ready)
        .expect("the child reached the crash gate");
    assert_eq!(ready[0], b'R', "the child stopped at the crash gate");

    // The real §9 crash: SIGKILL the process that performs the compaction.
    let child_pid = child.id();
    child.kill().expect("SIGKILL the store.compact process");
    let status = child.wait().expect("the killed process exits");
    assert_eq!(
        status.signal(),
        Some(9),
        "the store.compact process was SIGKILLed: {status:?}"
    );
    drop(stream);
    let _ = std::fs::remove_file(&gate);
    child_pid
}

/// Every `<store>.lfs-rebuild-` entry beside the Store file (main scratch and sidecars), sorted.
fn rebuild_entries(store: &Path) -> Vec<PathBuf> {
    let name = store
        .file_name()
        .expect("store file name")
        .to_string_lossy();
    let prefix = format!("{name}.lfs-rebuild-");
    let mut found = Vec::new();
    if let Ok(entries) = std::fs::read_dir(store.parent().expect("store parent")) {
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                found.push(entry.path());
            }
        }
    }
    found.sort();
    found
}

/// The fixture: a Store, one project, a Branch whose commit writes a large
/// blob, and then a `§3 none` baseline that names `G` without moving it.
fn fixture(tag: &str) -> (PathBuf, PathBuf, u64, Vec<(String, String)>) {
    let home = tempdir(&format!("g65-home-{tag}"));
    let source = tempdir(&format!("g65-src-{tag}"));
    std::fs::write(source.join("a.txt"), b"the retained bytes\n").unwrap();
    call(&home, &["store", "create", "s"]);
    call(&home, &["project", "init", "s/p", source.to_str().unwrap()]);
    call(&home, &["branch", "fork", "s/p", "check-mount", "main"]);
    call(&home, &["branch", "fork", "s/p", "dev", "main"]);
    // A large blob so its pack is wholly dead once `dev` is soft-removed, and
    // large enough that the rebuild threshold (`dead >= 10% of total`) holds.
    let big: Vec<u8> = (0..256 * 1024).map(|at| (at % 251) as u8).collect();
    let written = run_with_stdin(
        &mut layerfs(&home, &["file", "write", "s/p", "dev", "/big"]),
        &big,
    );
    assert!(written.status.success(), "{}", text(&written.stderr));

    // Nothing is dead yet: §3 `none`, so the generation does not move. This
    // names `G`, the generation every crash arm starts from.
    let baseline = compact(&home);
    assert_eq!(
        baseline.get_text("outcome"),
        Some("unchanged"),
        "{baseline:?}"
    );
    let (before, after) = generations(&baseline);
    assert_eq!(before, after, "a `none` run moves no generation");

    // One wholly dead pack: the Branch that wrote `/big` is soft-removed and
    // its objects become unreachable; the next run must reclaim them.
    call(&home, &["branch", "remove", "s/p", "dev"]);
    let heads = branch_heads(&home, "s/p");
    (home, source, before, heads)
}

fn exercise(arm: Arm) {
    let (home, source, generation, heads) = fixture(&arm.failpoint.to_lowercase());
    let store = home.join("store/s/store.sqlite");
    assert!(store.is_file(), "{}", store.display());

    let child_pid = crash_and_kill(&home, arm.failpoint);

    // §9 crash state, read before any handle opens the Store: the exact
    // per-run `.lfs-rebuild-*` set beside the live file, raw `phase=compact`
    // marker naming this owner, and the sidecars the kill leaves.
    let rebuilds = rebuild_entries(&store);
    let targets: Vec<&PathBuf> = rebuilds
        .iter()
        .filter(|p| p.file_name().unwrap().to_string_lossy().ends_with(".db"))
        .collect();
    let visits: Vec<&PathBuf> = rebuilds
        .iter()
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with(".visited")
        })
        .collect();
    assert_eq!(
        targets.len(),
        usize::from(arm.target),
        "staged .db target count at {}: {rebuilds:?}",
        arm.failpoint
    );
    assert_eq!(
        visits.len(),
        usize::from(arm.visited),
        "visited .visited count at {}: {rebuilds:?}",
        arm.failpoint
    );
    assert_eq!(
        rebuilds.len(),
        targets.len() + visits.len(),
        "no stray sidecars on scratch at {}",
        arm.failpoint
    );
    assert!(
        !with_suffix(&store, ".compact").exists(),
        "legacy .compact never written at {}",
        arm.failpoint
    );
    assert!(
        with_suffix(&store, ".compact-op").exists(),
        "op record at {}",
        arm.failpoint
    );
    {
        let marker = std::fs::read_to_string(with_suffix(&store, ".compact-op")).unwrap();
        let phases: Vec<&str> = marker.lines().filter(|l| l.starts_with("phase=")).collect();
        assert_eq!(phases, vec!["phase=compact"], "raw marker phase: {marker}");
        assert!(
            marker
                .lines()
                .any(|l| l == format!("owner_pid={child_pid}")),
            "marker owner {child_pid}: {marker}"
        );
        assert!(
            marker.lines().any(|l| l == "returned=0"),
            "killed before returned write: {marker}"
        );
    }
    if arm.live_sidecars {
        assert!(
            with_suffix(&store, "-wal").exists(),
            "the killed session's WAL at {}",
            arm.failpoint
        );
        assert!(
            with_suffix(&store, "-shm").exists(),
            "the killed session's shared memory at {}",
            arm.failpoint
        );
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        if arm.live_sidecars && suffix != "-journal" {
            continue;
        }
        assert!(
            !with_suffix(&store, suffix).exists(),
            "sidecar {suffix} beside the Store at {}",
            arm.failpoint
        );
        for target in &targets {
            assert!(
                !with_suffix(target, suffix).exists(),
                "sidecar {suffix} beside staged {} at {}",
                target.display(),
                arm.failpoint
            );
        }
    }

    // `store get --with live` (§11) reads the recorded run: a dead compaction
    // sidecar no longer marks the Store `broken` `unresolved`, so it reads `ready`
    // without touching the sidecar; the next compaction adopts and cleans it.
    let observed = call(&home, &["store", "get", "s", "--with", "live", "--detail"]);
    assert_eq!(observed.get_text("state"), Some("ready"), "{observed:?}");
    assert_eq!(observed.get_text("reason"), None, "{observed:?}");
    assert_eq!(observed.get_text("fix"), None, "{observed:?}");
    assert_settled_invariants(
        &home,
        "s",
        &SettledExpect {
            call: "store.compact",
            phase: Some("mark"),
            committed: arm.installed,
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
            mount: MountCheck::HostExisting {
                project: "s/p",
                branch: "check-mount",
                verify_path: Some("/a.txt"),
                verify_text: Some("the retained bytes\n"),
            },
            leftovers: None,
        },
    );

    // The next run judges the leftover: a rebuild from `G` before install, and
    // the recorded `Rebuild` G -> G + 1 report after it (F41-1: an installed
    // `G + 1` answers that report instead of re-deciding to `none` on the
    // already rebuilt Store), and no residue either way.
    let recovered = compact(&home);
    assert_eq!(
        recovered.get_text("outcome"),
        Some("compacted"),
        "{recovered:?}"
    );
    assert_eq!(
        generations(&recovered),
        (generation, generation + 1),
        "{recovered:?}"
    );
    if arm.installed {
        assert!(
            recovered.get_int("dead_bytes").unwrap_or(0) > 0,
            "the adopted report keeps the collected bytes at {}: {recovered:?}",
            arm.failpoint
        );
    }
    assert_eq!(recovered.get_int("residue_bytes"), Some(0), "{recovered:?}");
    assert!(
        matches!(recovered.get("residue_artifacts"), Some(SdkValue::List(items)) if items.is_empty()),
        "{recovered:?}"
    );

    // Nothing is left beside the Store (old or new scratch), and the marker is settled.
    assert!(
        rebuild_entries(&store).is_empty(),
        "no .lfs-rebuild-* left at {}",
        arm.failpoint
    );
    for path in [
        with_suffix(&store, ".compact"),
        with_suffix(&store, ".compact-visited"),
        with_suffix(&store, ".compact-op"),
    ] {
        assert!(
            !path.exists(),
            "{} left at {}",
            path.display(),
            arm.failpoint
        );
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        assert!(
            !with_suffix(&store, suffix).exists(),
            "sidecar {suffix} left at {}",
            arm.failpoint
        );
    }
    let settled = call(&home, &["store", "get", "s", "--with", "live", "--detail"]);
    assert_eq!(settled.get("op"), Some(&SdkValue::Null), "{settled:?}");
    assert_eq!(settled.get_text("state"), Some("ready"), "{settled:?}");

    // The retained layer still reads, and the store passes the doctor: the
    // dead pack is collected while the live one is intact.
    let stats = call(&home, &["project", "stats", "s/p"]);
    assert!(stats.get_int("file_count").unwrap_or(0) >= 1, "{stats:?}");
    call(&home, &["file", "stat", "s/p", "main", "/a.txt"]);
    let doctor = call(&home, &["store", "doctor", "s", "--detail"]);
    assert_eq!(doctor.get_text("status"), Some("ok"), "{doctor:?}");
    if let Some(rollup) = doctor.get("rollup").and_then(|r| r.get_text("status")) {
        assert_eq!(rollup, "ok", "{doctor:?}");
    }

    assert_settled_invariants(
        &home,
        "s",
        &SettledExpect {
            call: "store.compact",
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
                expected_text: Some("the retained bytes\n"),
            }),
            mount: MountCheck::Host {
                project: "s/p",
                from_branch: "main",
                verify_path: Some("/a.txt"),
                verify_text: Some("the retained bytes\n"),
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

macro_rules! sigkill_at {
    ($name:ident, $failpoint:literal, $installed:literal, $target:literal, $visited:literal, $live_sidecars:literal) => {
        #[test]
        fn $name() {
            exercise(Arm {
                failpoint: $failpoint,
                installed: $installed,
                target: $target,
                visited: $visited,
                live_sidecars: $live_sidecars,
            });
        }
    };
}

// The mark phase: the open session and admission intent at `BeforeSeal` (the
// kill leaves the writer's WAL sidecars), the sealed Store at `AfterSeal`.
sigkill_at!(sigkill_before_seal, "BeforeSeal", false, false, true, true);
sigkill_at!(sigkill_after_seal, "AfterSeal", false, false, true, false);
// The build: immediately before the fresh file's first write, and after the
// staged Store is built.
sigkill_at!(sigkill_before_load, "BeforeLoad", false, false, true, false);
sigkill_at!(sigkill_after_build, "AfterBuild", false, true, true, false);
// The verification and the install boundary.
sigkill_at!(
    sigkill_during_verify,
    "DuringVerify",
    false,
    true,
    true,
    false
);
sigkill_at!(
    sigkill_before_install,
    "BeforeInstall",
    false,
    true,
    true,
    false
);
// Installed at `G + 1`: after the rename, and partway through the cleanup
// settle (the phase §11 records for it).
sigkill_at!(
    sigkill_after_install,
    "AfterInstall",
    true,
    false,
    true,
    false
);
sigkill_at!(
    sigkill_during_settle,
    "DuringSettle",
    true,
    false,
    false,
    false
);

#[test]
fn sigint_and_sigterm_during_build_before_commit_stop_cleanly() {
    use nix::sys::signal::{kill, Signal};
    use nix::unistd::Pid;
    use std::io::BufRead;
    use std::sync::mpsc;

    for (which, tag) in [(Signal::SIGINT, "int"), (Signal::SIGTERM, "term")] {
        let home = tempdir(&format!("g65-sig-{tag}-home"));
        let source = tempdir(&format!("g65-sig-{tag}-src"));
        std::fs::write(source.join("a.txt"), b"the retained bytes\n").unwrap();
        call(&home, &["store", "create", "s"]);
        call(&home, &["project", "init", "s/p", source.to_str().unwrap()]);
        call(&home, &["branch", "fork", "s/p", "dev", "main"]);
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let big: Vec<u8> = (0..(16 << 20))
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect();
        let written = run_with_stdin(
            &mut layerfs(&home, &["file", "write", "s/p", "dev", "/big"]),
            &big,
        );
        assert!(written.status.success(), "{}", text(&written.stderr));
        call(&home, &["branch", "remove", "s/p", "dev"]);
        let heads = branch_heads(&home, "s/p");

        let mut child = Command::new(LAYERFS)
            .args(["store", "compact", "s", "--json", "--progress", "--detail"])
            .env("LAYERFS_ROOT", crate::root::root_of(&home))
            .env("LAYERFS_PROGRESS_JSON", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (tx, rx) = mpsc::channel();
        let stderr = child.stderr.take().unwrap();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stderr)
                .lines()
                .map_while(Result::ok)
            {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut seen = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = rx
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("no build phase: {seen:?}"));
            let phase = json::parse(&line)
                .ok()
                .and_then(|e| e.get_text("phase").map(str::to_owned));
            seen.push(line);
            if phase.as_deref() == Some("build") {
                break;
            }
        }
        kill(Pid::from_raw(child.id() as i32), which).unwrap();
        let status = child.wait().unwrap();
        if status.code() == Some(130) {
            while let Ok(line) = rx.recv_timeout(Duration::from_secs(5)) {
                seen.push(line);
            }
            let refusal = seen
                .iter()
                .map(String::as_str)
                .map(str::trim)
                .rfind(|l| l.starts_with('{') && l.contains("\"error\""))
                .and_then(|l| json::parse(l).ok())
                .unwrap_or_else(|| panic!("no Stopped JSON on stderr: {seen:?}"));
            assert_eq!(refusal.get_text("error"), Some("Stopped"), "{refusal:?}");
            assert_eq!(
                refusal.get("detail").and_then(|d| d.get("committed")),
                Some(&SdkValue::Bool(false))
            );
            let stopped_phase = refusal
                .get("detail")
                .and_then(|d| d.get_text("phase"))
                .expect("stopped phase")
                .to_owned();
            assert_settled_invariants(
                &home,
                "s",
                &SettledExpect {
                    call: "store.compact",
                    phase: Some(&stopped_phase),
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
            let recovered = compact(&home);
            assert_eq!(recovered.get_text("outcome"), Some("compacted"));
        } else {
            // If build+install finished before signal delivery, Store must still be healthy and compacted.
            assert_eq!(status.code(), Some(0), "{status:?}: {seen:?}");
        }
        assert_settled_invariants(
            &home,
            "s",
            &SettledExpect {
                call: "store.compact",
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
                    expected_text: Some("the retained bytes\n"),
                }),
                mount: MountCheck::Host {
                    project: "s/p",
                    from_branch: "main",
                    verify_path: Some("/a.txt"),
                    verify_text: Some("the retained bytes\n"),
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
}
