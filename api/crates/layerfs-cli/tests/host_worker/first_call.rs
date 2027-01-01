#![cfg(all(feature = "machine", any(target_os = "macos", target_os = "linux")))]
//! The first CLI call with no ready host worker (#833): it runs on its
//! direct route, chosen before anything is sent, and starts the worker in
//! the background for the next call, once however many callers race.

use crate::fixture::Fixture;
use crate::proof;
use layerfs_api::home::paths;
use layerfs_api::names::HOST_MACHINE;
use layerfs_home::log::rotate::ROTATE_AT;
use layerfs_protocol::sdk::SdkValue;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const CLI: &str = env!("CARGO_BIN_EXE_layerfs");
const READ: &[&str] = &["file", "read", "shop/api", "main", "/hello"];
const TEXT: &str = "the host worker proof\n";

/// One CLI call of `words` on `home`, answered in JSON, its route lines
/// appended to `trace`.
fn traced(home: &Path, trace: &Path, words: &[&str]) -> Output {
    Command::new(CLI)
        .args(words)
        .arg("--json")
        .env("LAYERFS_ROOT", crate::root::root_of(home))
        .env("LAYERFS_TRACE", trace)
        .env_remove("LAYERFS_TRACE_STEP")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn read_ok(home: &Path, trace: &Path) {
    let out = traced(home, trace, READ);
    assert!(out.status.success(), "{out:?}");
    let value = layerfs_api::json::parse(std::str::from_utf8(&out.stdout).unwrap()).unwrap();
    assert_eq!(value.get_text("text"), Some(TEXT), "{value:?}");
}

/// The trace's lines of `event`.
fn events(trace: &Path, event: &str) -> Vec<SdkValue> {
    std::fs::read_to_string(trace)
        .unwrap_or_default()
        .lines()
        .map(|line| layerfs_api::json::parse(line).unwrap())
        .filter(|line| line.get_text("event") == Some(event))
        .collect()
}

/// The worker's ping, once its management endpoint answers.
fn ready(home: &Fixture) -> SdkValue {
    proof::wait_for("the background-started worker", || {
        std::os::unix::net::UnixStream::connect(&home.paths.control)
            .ok()
            .map(|_| ())
    });
    home.ping()
}

#[test]
fn the_first_call_runs_direct_and_the_next_one_reaches_the_started_worker() {
    let home = proof::create();
    let trace = home.paths.home.join("first.jsonl");
    read_ok(&home.paths.home, &trace);
    let routes = events(&trace, "worker.route");
    assert_eq!(routes.len(), 1, "{routes:?}");
    assert_eq!(routes[0].get_text("route"), Some("direct"));
    assert_eq!(routes[0].get_text("reason"), Some("worker started"));
    assert_eq!(routes[0].get_text("op"), Some("store.call"));
    assert!(events(&trace, "worker.connection").is_empty());

    // the worker it started becomes ready without another call, having
    // served none, and keeps no caller's startup lock
    let first = ready(&home);
    assert_eq!(first.get_int("requests"), Some(0), "{first:?}");
    assert_eq!(first.get_int("stores"), Some(0), "{first:?}");
    let startup = paths::host_worker_startup_lock(&home.paths.home);
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(startup)
        .unwrap();
    proof::wait_for("the startup lock's release", || {
        layerfs_api::home::flock::try_lock(&lock, true)
            .unwrap()
            .then_some(())
    });
    let next = home.paths.home.join("next.jsonl");
    read_ok(&home.paths.home, &next);
    assert!(events(&next, "worker.route").is_empty());
    let connections = events(&next, "worker.connection");
    assert_eq!(connections.len(), 1, "{connections:?}");
    assert!(connections[0].get_bool("sent"));
    let after = home.ping();
    assert_eq!(after.get_int("pid"), first.get_int("pid"));
    // the routed read opened the Store there
    assert_eq!(after.get_int("stores"), Some(1), "{after:?}");
    home.drain();
}

/// Starts `count` first calls at once; answers each one's route reason once
/// all have answered.
fn race(home: &Fixture, tag: &str, count: usize) -> Vec<String> {
    let traces: Vec<_> = (0..count)
        .map(|index| home.paths.home.join(format!("{tag}-{index}.jsonl")))
        .collect();
    let calls: Vec<_> = traces
        .iter()
        .map(|trace| {
            Command::new(CLI)
                .args(READ)
                .env("LAYERFS_ROOT", crate::root::root_of(&home.paths.home))
                .env("LAYERFS_TRACE", trace)
                .env_remove("LAYERFS_TRACE_STEP")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for call in calls {
        let out = call.wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
    }
    traces
        .iter()
        .flat_map(|trace| events(trace, "worker.route"))
        .map(|line| line.get_text("reason").unwrap().to_owned())
        .collect()
}

/// One of `reasons` started the worker and the others found it starting.
fn one_started(reasons: &[String]) {
    let started = reasons.iter().filter(|r| *r == "worker started").count();
    assert_eq!(started, 1, "{reasons:?}");
    assert!(
        reasons
            .iter()
            .all(|r| matches!(r.as_str(), "worker started" | "worker starting")),
        "{reasons:?}"
    );
}

#[test]
fn concurrent_first_calls_start_one_worker() {
    let home = proof::create();
    one_started(&race(&home, "race", 8));
    let ping = ready(&home);
    // one worker ran: a second would have logged that another owns the home
    let log = std::fs::read_to_string(paths::worker_log(&home.paths.home)).unwrap_or_default();
    assert!(!log.contains("another host worker owns"), "{log}");
    assert!(ping.get_int("pid").is_some());
    home.drain();
}

fn failure_lines(log: &Path) -> usize {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter(|line| line.contains("background start failed: "))
        .count()
}

/// A failed start leaves no state behind: on the same home and log, the
/// next wave of first calls starts one worker, which serves the call after
/// them, and no failure line or start-note file follows.
#[test]
fn a_failed_background_start_logs_its_reason_and_the_next_wave_starts_one_worker() {
    let home = proof::create();
    // a directory where the startup lock file belongs refuses the lock
    let startup = paths::host_worker_startup_lock(&home.paths.home);
    std::fs::create_dir(&startup).unwrap();
    let log = paths::worker_log(&home.paths.home);
    let trace = home.paths.home.join("failed.jsonl");
    read_ok(&home.paths.home, &trace);
    let routes = events(&trace, "worker.route");
    assert_eq!(routes.len(), 1, "{routes:?}");
    let reason = routes[0].get_text("reason").unwrap();
    assert!(reason.starts_with("worker start failed: "), "{reason}");
    assert!(!home.paths.socket.exists());
    let text = std::fs::read_to_string(&log).expect("worker.log");
    assert_eq!(failure_lines(&log), 1, "{text}");
    assert!(
        text.contains(reason.strip_prefix("worker start failed: ").unwrap()),
        "{text}"
    );

    // only the trigger goes: the same home and log, then a wave of callers
    std::fs::remove_dir(&startup).unwrap();
    one_started(&race(&home, "wave", 8));
    let first = ready(&home);
    let after = home.paths.home.join("after.jsonl");
    read_ok(&home.paths.home, &after);
    assert!(events(&after, "worker.route").is_empty());
    assert_eq!(home.ping().get_int("pid"), first.get_int("pid"));
    assert_eq!(failure_lines(&log), 1);
    let dir = paths::machine_dir(&home.paths.home, HOST_MACHINE);
    assert!(!dir.join("worker-starting.json").exists());
    assert!(!dir.join("worker-start-failed.json").exists());
    home.drain();
}

/// Concurrent callers that cannot take the startup lock each log one whole
/// line: one `write` to a file opened to append, with no lock.
#[test]
fn concurrent_failed_starts_log_whole_lines() {
    let home = proof::create();
    std::fs::create_dir(paths::host_worker_startup_lock(&home.paths.home)).unwrap();
    let reasons = race(&home, "blocked", 8);
    assert_eq!(reasons.len(), 8, "{reasons:?}");
    let reason = reasons[0].strip_prefix("worker start failed: ").unwrap();
    let whole = format!("layerfs host worker: background start failed: {reason}");
    let text = std::fs::read_to_string(paths::worker_log(&home.paths.home)).unwrap();
    assert!(text.ends_with('\n'), "{text}");
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 8, "{text}");
    assert!(lines.iter().all(|line| *line == whole), "{text}");
}

/// A failed start, which cannot rotate the log without the startup lock,
/// appends its line to a log below the rotation size and does not grow one
/// that reached it. The log is private (a `0700` folder and a `0600` file),
/// as its opener requires, so the size alone decides.
#[test]
fn a_failed_start_does_not_grow_a_log_at_the_rotation_size() {
    use std::os::unix::fs::PermissionsExt;
    let home = proof::create();
    std::fs::create_dir(paths::host_worker_startup_lock(&home.paths.home)).unwrap();
    let log = paths::worker_log(&home.paths.home);
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    let private = |path: &Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap()
    };
    private(log.parent().unwrap(), 0o700);
    for (size, lines) in [(ROTATE_AT - 1, 1), (ROTATE_AT, 0)] {
        let full = std::fs::File::create(&log).unwrap();
        full.set_len(size).unwrap();
        private(&log, 0o600);
        let trace = home.paths.home.join(format!("full-{size}.jsonl"));
        read_ok(&home.paths.home, &trace);
        let reason = events(&trace, "worker.route")[0]
            .get_text("reason")
            .map(str::to_owned);
        assert!(reason.unwrap().starts_with("worker start failed: "));
        assert_eq!(failure_lines(&log), lines, "{size}");
        let grown = std::fs::metadata(&log).unwrap().len();
        assert_eq!(grown > size, lines == 1, "{size} -> {grown}");
        if size == ROTATE_AT {
            assert_eq!(grown, ROTATE_AT);
        }
        assert!(!paths::worker_log(&home.paths.home)
            .with_file_name("worker.1.log")
            .exists());
    }
}

/// A worker that fails before it publishes its endpoints says why in
/// `log/worker.log`, its stderr, while its caller's call still succeeds.
#[test]
fn a_worker_that_fails_before_publishing_logs_why() {
    let home = proof::create();
    // a regular file where the streamed-write socket belongs cannot be
    // replaced, so the worker stops before it publishes
    let writes = paths::host_worker_writes(&home.paths.home);
    std::fs::write(&writes, b"not a socket").unwrap();
    let trace = home.paths.home.join("prepublish.jsonl");
    read_ok(&home.paths.home, &trace);
    let routes = events(&trace, "worker.route");
    assert_eq!(routes[0].get_text("reason"), Some("worker started"));
    let log = paths::worker_log(&home.paths.home);
    proof::wait_for("the worker's failure line", || {
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        let failed = "layerfs host worker: host worker remove stale socket: expected an owner-controlled socket";
        text.contains(failed).then_some(())
    });
    assert_eq!(failure_lines(&log), 0);
    assert_eq!(std::fs::read(&writes).unwrap(), b"not a socket");
    // neither the caller nor the failed worker leaves a start note
    let dir = paths::machine_dir(&home.paths.home, HOST_MACHINE);
    assert!(!dir.join("worker-starting.json").exists());
    assert!(!dir.join("worker-start-failed.json").exists());
}

/// Guard test: passes before and after the start notes went; the call keeps
/// its direct answer when the log cannot be opened either.
#[test]
fn a_failed_background_start_without_an_openable_log_keeps_the_direct_answer() {
    let home = proof::create();
    // the worker's log cannot be opened, so the start fails at spawn
    let log = paths::worker_log(&home.paths.home);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&log)
        .unwrap();
    let trace = home.paths.home.join("failed.jsonl");
    read_ok(&home.paths.home, &trace);
    let routes = events(&trace, "worker.route");
    assert_eq!(routes.len(), 1, "{routes:?}");
    let reason = routes[0].get_text("reason").unwrap();
    assert!(reason.starts_with("worker start failed: "), "{reason}");
    assert!(reason.contains("worker log"), "{reason}");
    assert!(!home.paths.socket.exists());

    // once the log path is usable, the next call starts the worker
    std::fs::remove_dir(&log).unwrap();
    let again = home.paths.home.join("again.jsonl");
    read_ok(&home.paths.home, &again);
    let routes = events(&again, "worker.route");
    assert_eq!(routes[0].get_text("reason"), Some("worker started"));
    ready(&home);
    home.drain();
}

/// SDK power management discovers its matching installation through PATH.
fn cli_on_path() {
    let bin = Path::new(CLI).parent().unwrap();
    let previous = std::env::var_os("PATH").unwrap_or_default();
    if std::env::split_paths(&previous).any(|entry| entry == bin) {
        return;
    }
    let search = std::iter::once(bin.to_owned()).chain(std::env::split_paths(&previous));
    std::env::set_var("PATH", std::env::join_paths(search).unwrap());
}

#[test]
fn a_descriptor_the_caller_was_given_does_not_stay_open_in_the_started_worker() {
    let home = proof::create();
    let trace = home.paths.home.join("inherit.jsonl");
    // The CLI gets a pipe's write end as descriptor 3 without close-on-exec,
    // as a caller's IPC channel or jobserver is passed; its stderr is
    // /dev/null, so the pipe ends when every holder of descriptor 3 ends.
    let mut call = Command::new("/bin/sh")
        .args(["-c", r#"exec "$0" "$@" 3>&2 2>/dev/null"#, CLI])
        .args(READ)
        .env("LAYERFS_ROOT", crate::root::root_of(&home.paths.home))
        .env("LAYERFS_TRACE", &trace)
        .env_remove("LAYERFS_TRACE_STEP")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut passed = call.stderr.take().unwrap();
    let mut stdout = call.stdout.take().unwrap();
    let (sent, ended) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut rest = Vec::new();
        let read = std::io::Read::read_to_end(&mut passed, &mut rest).map(|_| rest);
        let _ = sent.send(read);
    });
    let mut answer = String::new();
    std::io::Read::read_to_string(&mut stdout, &mut answer).unwrap();
    assert!(call.wait().unwrap().success(), "{answer}");
    assert!(answer.contains("the host worker proof"), "{answer}");
    let routes = events(&trace, "worker.route");
    assert_eq!(routes.len(), 1, "{routes:?}");
    assert_eq!(routes[0].get_text("reason"), Some("worker started"));
    // the pipe ends with the CLI, while the worker it started runs on
    let rest = ended
        .recv_timeout(Duration::from_secs(10))
        .expect("the passed pipe ends once the CLI exits")
        .unwrap();
    assert!(rest.is_empty(), "{rest:?}");
    let ping = ready(&home);
    assert!(ping.get_int("pid").is_some(), "{ping:?}");
    home.drain();
}

/// Leftover start notes are neither read nor removed. Fails before the
/// notes went: the earlier build cleared them once the worker started,
/// which `pending.exists() && failed.exists()` catches.
#[test]
fn start_notes_left_by_an_earlier_build_have_no_effect() {
    let home = proof::create();
    let dir = paths::machine_dir(&home.paths.home, HOST_MACHINE);
    let pending = dir.join("worker-starting.json");
    let failed = dir.join("worker-start-failed.json");
    layerfs_api::home::write_record(
        &pending,
        &SdkValue::map([("at", SdkValue::Int(1)), ("pid", SdkValue::Int(1))]),
    )
    .unwrap();
    layerfs_api::home::write_record(
        &failed,
        &SdkValue::map([
            ("at", SdkValue::Int(1)),
            ("by", SdkValue::text("worker")),
            ("launch", SdkValue::text("background")),
            ("pid", SdkValue::Int(1)),
            ("message", SdkValue::text("stand-in failure")),
        ]),
    )
    .unwrap();

    // the next call starts a worker on its direct route; the leftover
    // records neither fail the route nor block the worker
    let trace = home.paths.home.join("legacy.jsonl");
    read_ok(&home.paths.home, &trace);
    let routes = events(&trace, "worker.route");
    assert_eq!(routes.len(), 1, "{routes:?}");
    assert_eq!(routes[0].get_text("reason"), Some("worker started"));
    let ping = ready(&home);
    assert!(ping.get_int("pid").is_some());
    assert_eq!(failure_lines(&paths::worker_log(&home.paths.home)), 0);
    // an earlier build removed both here
    assert!(pending.exists() && failed.exists());
    home.drain();
}

#[test]
fn a_stopped_host_machine_refuses_and_starts_no_worker() {
    cli_on_path();
    let home = proof::create();
    proof::Cli::spawn(&home.paths.home, &["machine", "stop", HOST_MACHINE]).ok();
    let trace = home.paths.home.join("stopped.jsonl");
    let began = Instant::now();
    let out = traced(&home.paths.home, &trace, READ);
    assert!(!out.status.success(), "{out:?}");
    let bytes = if out.stdout.is_empty() {
        &out.stderr
    } else {
        &out.stdout
    };
    let refusal = layerfs_api::json::parse(std::str::from_utf8(bytes).unwrap()).unwrap();
    assert_eq!(
        refusal.get_text("error"),
        Some("Unavailable"),
        "{refusal:?}"
    );
    assert!(events(&trace, "worker.route").is_empty());
    std::thread::sleep(Duration::from_millis(200).saturating_sub(began.elapsed()));
    assert!(!home.paths.socket.exists());
    assert!(!paths::worker_log(&home.paths.home).exists());
    assert!(home.paths.try_hold().unwrap().is_some());
}
