//! Acceptance checks for W2-469 PR4, FUSE side (standards 1, 2 and 6).
//!
//! Real kernel FUSE mounts over an installed Store through the public daemon
//! Service. Every test cleans up its own mount, holder process and fixture
//! before asserting, so a base failure leaves no residue behind.
#![cfg(target_os = "linux")]

#[allow(dead_code)]
#[path = "support/installed_store.rs"]
mod installed;
#[allow(dead_code)]
#[path = "support/mounted.rs"]
mod mounted;
use mounted::fusectl;

use layerfs_daemon::bootstrap::open_store;
use layerfs_daemon::workspace::Failure;
use layerfs_protocol::daemon::{AbortDisposition, ControlCode, DetachDisposition, Reply, Request};
use layerfs_storage::ReservationBlocks;
use mounted::{mount_entry, Harness};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Holder {
    child: Child,
}

impl Holder {
    fn spawn(mode: &str, mount: &Path) -> Self {
        let mut command = Command::new("bash");
        match mode {
            "cwd" => {
                command
                    .args(["-c", "echo held; exec sleep 60"])
                    .current_dir(mount);
            }
            "descriptor" => {
                let file = mount.join("file-000000");
                command
                    .args([
                        "-c",
                        "exec 3<\"$1\"; echo held; exec sleep 60",
                        "holder",
                        &file.to_string_lossy(),
                    ])
                    .current_dir("/");
            }
            other => panic!("unknown holder mode {other}"),
        }
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn holder");
        let stdout = child.stdout.take().unwrap();
        let mut line = String::new();
        BufReader::new(stdout)
            .read_line(&mut line)
            .expect("read holder marker");
        assert_eq!(line.trim(), "held", "holder did not reach its reference");
        Self { child }
    }

    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn setup(label: &str) -> (installed::Fixture, Harness) {
    let fixture = installed::Fixture::new(1, label);
    let store = open_store(
        fixture.config.clone(),
        installed::BINDING,
        installed::CURSOR,
        4,
        2 * 1024 * 1024,
        ReservationBlocks::default(),
    )
    .unwrap();
    let harness = Harness::new(store, &fixture.directory, fixture.branch);
    (fixture, harness)
}

fn detach_leftover(directory: &str) {
    if mount_entry(directory).is_none() {
        return;
    }
    let _ = Command::new("umount")
        .args(["-l", directory])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let deadline = Instant::now() + Duration::from_secs(2);
    while mount_entry(directory).is_some() && Instant::now() < deadline {
        let _ = Command::new("fusermount3")
            .args(["-uz", directory])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        std::thread::yield_now();
    }
}

fn wait_until(mut condition: impl FnMut() -> bool, wait: Duration) -> bool {
    let deadline = Instant::now() + wait;
    while !condition() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::yield_now();
    }
    true
}

fn finish(fixture: installed::Fixture, harness: Harness) {
    harness.stop_retained();
    let _ = fs::remove_dir_all(&fixture.directory);
}

fn thread_count() -> usize {
    fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("Threads:"))
        .and_then(|value| value.trim().parse().ok())
        .expect("Threads count")
}

/// Standard 1: an open descriptor or a working directory inside the mount
/// does not retain the Workspace; one forced unmount answers force_unmounted,
/// leaves the kernel mount table immediately, and releases registry + overlay.
#[test]
fn force_unmount_with_held_cwd_or_descriptor_is_one_shot_without_residue() {
    fusectl::mount();
    let (fixture, harness) = setup("accept-469-std1");
    let mut deviations: Vec<String> = Vec::new();

    for (tag, mode) in [(1u8, "cwd"), (2u8, "descriptor")] {
        let ready = harness.mount(tag);
        let token = ready.token;
        let directory = ready.directory.clone();
        let overlay = fixture
            .directory
            .join(format!("{}.sqlite", token.namespace));
        let mut holder = Holder::spawn(mode, Path::new(&directory));
        if !holder.alive() {
            deviations.push(format!("{mode}: holder exited before force"));
        }
        let outcome = harness.try_unmount(token);
        match &outcome {
            Ok(done) => match &done.reply {
                Reply::ForceUnmounted(closed) => {
                    if closed.token != token {
                        deviations.push(format!("{mode}: reply names the wrong token"));
                    }
                    if closed.outcome.facts.detach != DetachDisposition::Detached {
                        deviations.push(format!(
                            "{mode}: detach was {:?}, not Detached",
                            closed.outcome.facts.detach
                        ));
                    }
                    if closed.outcome.facts.abort != AbortDisposition::Written {
                        deviations.push(format!(
                            "{mode}: abort was {:?}, not Written",
                            closed.outcome.facts.abort
                        ));
                    }
                }
                other => deviations.push(format!("{mode}: unexpected reply {other:?}")),
            },
            Err(Failure::Retained(custody)) => {
                deviations.push(format!("{mode}: terminal unmount retained {custody:?}"));
            }
            Err(other) => deviations.push(format!("{mode}: terminal unmount failed {other:?}")),
        }
        if mount_entry(&directory).is_some() {
            deviations.push(format!("{mode}: mount row still present after unmount"));
        }
        if !wait_until(
            || {
                matches!(
                    harness.service.execute_control(&Request::Status(token)),
                    Err(Failure::Rejected(ControlCode::Missing, _))
                )
            },
            Duration::from_secs(2),
        ) {
            deviations.push(format!("{mode}: registry token was not released"));
        }
        if !wait_until(|| !overlay.exists(), Duration::from_secs(2)) {
            deviations.push(format!("{mode}: overlay file was not released"));
        }
        drop(holder);
        detach_leftover(&directory);
    }

    finish(fixture, harness);
    assert!(
        deviations.is_empty(),
        "standard 1 deviations: {deviations:#?}"
    );
}

/// Standard 2: a Workspace with unknown Commit custody is force-unmounted
/// without `force:custody`; the receipt preserves CommitKnowledge::Unknown.
#[cfg(feature = "daemon-fault")]
#[test]
fn unknown_commit_force_unmount_succeeds_and_keeps_unknown_fact() {
    use layerfs_daemon::workspace::fault::{arm, FaultPoint};
    use layerfs_protocol::daemon::{Activity, CommitControl, CommitKnowledge};

    fusectl::mount();
    let (fixture, harness) = setup("accept-469-std2");
    let token = harness.bind(3);
    let overlay = fixture
        .directory
        .join(format!("{}.sqlite", token.namespace));
    let ready = harness.attach(token);
    let directory = ready.directory.clone();
    let mut deviations: Vec<String> = Vec::new();

    let staged = {
        let _guard = arm(FaultPoint::CommitPublish);
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            harness
                .service
                .execute_control(&Request::Commit(CommitControl {
                    caller: None,
                    token,
                    force: false,
                    message: None,
                    expected: None,
                }))
        }))
    };
    if staged.is_ok() {
        deviations.push("CommitPublish fault did not stage an unknown Commit".into());
    }
    let activity = harness.service.execute_control(&Request::Status(token));
    match activity {
        Ok(done) => match done.reply {
            Reply::Status(state) => {
                if state.activity != Activity::Uncertain {
                    deviations.push(format!(
                        "staged activity was {:?}, not Uncertain",
                        state.activity
                    ));
                }
            }
            other => deviations.push(format!("staging status replied {other:?}")),
        },
        Err(error) => deviations.push(format!("staging status failed: {error:?}")),
    }

    match harness.try_unmount(token) {
        Ok(done) => match &done.reply {
            Reply::ForceUnmounted(closed) => {
                match &closed.outcome.facts.commit {
                    CommitKnowledge::Unknown => {}
                    other => deviations
                        .push(format!("unknown Commit fact became {other:?}, not Unknown")),
                }
                if closed.outcome.facts.detach != DetachDisposition::Detached {
                    deviations.push(format!(
                        "unknown Commit unmount detach was {:?}",
                        closed.outcome.facts.detach
                    ));
                }
            }
            other => deviations.push(format!("unexpected unmount reply {other:?}")),
        },
        Err(Failure::Kernel(error)) => deviations.push(format!(
            "unknown Commit unmount refused: code={:?} phase={} detail={}",
            error.code, error.phase, error.detail
        )),
        Err(other) => deviations.push(format!("unknown Commit unmount failed: {other:?}")),
    }
    if mount_entry(&directory).is_some() {
        deviations.push("unknown Commit mount row survived unmount".into());
    }
    if !wait_until(
        || {
            matches!(
                harness.service.execute_control(&Request::Status(token)),
                Err(Failure::Rejected(ControlCode::Missing, _))
            )
        },
        Duration::from_secs(2),
    ) {
        deviations.push("unknown Commit registry token survived unmount".into());
    }
    if !wait_until(|| !overlay.exists(), Duration::from_secs(2)) {
        deviations.push("unknown Commit overlay survived force".into());
    }
    detach_leftover(&directory);

    finish(fixture, harness);
    assert!(
        deviations.is_empty(),
        "standard 2 deviations: {deviations:#?}"
    );
}

/// Standard 6: at least ten real mount cycles, mixing dirty unheld mounts and
/// held-descriptor mounts over the single terminal unmount path, leave no
/// mount rows, tokens, overlay files, or thread leaks.
#[test]
fn mount_cycles_discard_and_force_leave_no_mount_or_thread_leak() {
    fusectl::mount();
    let (fixture, harness) = setup("accept-469-std6-loop");
    let mut deviations: Vec<String> = Vec::new();

    let warm = harness.mount(1);
    match harness.try_unmount(warm.token) {
        Ok(done) => match &done.reply {
            Reply::ForceUnmounted(closed)
                if closed.token == warm.token
                    && closed.outcome.facts.detach == DetachDisposition::Detached => {}
            other => deviations.push(format!("warm-up unmount replied {other:?}")),
        },
        Err(error) => deviations.push(format!("warm-up unmount failed: {error:?}")),
    }
    if mount_entry(&warm.directory).is_some() {
        deviations.push("warm-up left a mount row".into());
        detach_leftover(&warm.directory);
    }

    let baseline = thread_count();
    let mut completed = 0usize;
    if deviations.is_empty() {
        for round in 0..12u8 {
            let tag = 10 + round;
            let ready = harness.mount(tag);
            let token = ready.token;
            let directory = ready.directory.clone();
            let overlay = fixture
                .directory
                .join(format!("{}.sqlite", token.namespace));
            if round % 2 == 0 {
                let _ = fs::write(Path::new(&directory).join("cycle.txt"), b"discard");
                match harness.try_unmount(token) {
                    Ok(done) => match &done.reply {
                        Reply::ForceUnmounted(closed)
                            if closed.token == token
                                && closed.outcome.facts.detach == DetachDisposition::Detached => {}
                        other => {
                            deviations.push(format!("round {round} unmount replied {other:?}"))
                        }
                    },
                    Err(error) => {
                        deviations.push(format!("round {round} unmount failed: {error:?}"))
                    }
                }
            } else {
                let holder = Holder::spawn("descriptor", Path::new(&directory));
                match harness.try_unmount(token) {
                    Ok(done) => match &done.reply {
                        Reply::ForceUnmounted(closed)
                            if closed.token == token
                                && closed.outcome.facts.detach == DetachDisposition::Detached => {}
                        other => {
                            deviations.push(format!("round {round} held unmount replied {other:?}"))
                        }
                    },
                    Err(error) => {
                        deviations.push(format!("round {round} held unmount failed: {error:?}"))
                    }
                }
                drop(holder);
            }
            if mount_entry(&directory).is_some() {
                deviations.push(format!("round {round} left mount row at {directory}"));
                detach_leftover(&directory);
                break;
            }
            if !wait_until(
                || {
                    matches!(
                        harness.service.execute_control(&Request::Status(token)),
                        Err(Failure::Rejected(ControlCode::Missing, _))
                    )
                },
                Duration::from_secs(2),
            ) {
                deviations.push(format!("round {round} left registry token"));
                break;
            }
            if !wait_until(|| !overlay.exists(), Duration::from_secs(2)) {
                deviations.push(format!("round {round} left overlay file"));
                break;
            }
            completed += 1;
        }
    }
    if deviations.is_empty() {
        if completed != 12 {
            deviations.push(format!("only {completed} of 12 cycles completed"));
        }
        if !wait_until(|| thread_count() <= baseline + 1, Duration::from_secs(5)) {
            deviations.push(format!(
                "thread count {} did not return to baseline {baseline}",
                thread_count()
            ));
        }
    }

    finish(fixture, harness);
    assert!(
        deviations.is_empty(),
        "standard 6 loop deviations: {deviations:#?}"
    );
}
