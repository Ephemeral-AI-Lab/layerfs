//! The worker probe (layerfs-project#227 §2.3): `worker.answer`,
//! `worker.build` and `worker.retained`, against stand-in workers on
//! loopback (rewritten from `doctor_machine_target.rs`'s and
//! `doctor_fixes_host_machine.rs`'s worker endpoint, auth, compatibility
//! and ping cases). One hello and one ping, sent once; the home is left as
//! it was.
use layerfs_home::disk::{paths, write_entity, write_record};
use layerfs_inspect::doctor::probe::{self, Options, Probe};
use layerfs_inspect::doctor::verdict::{Blocked, Reason, Status, Verdict};
use layerfs_inspect::node::kind::{Id, Kind};
use layerfs_inspect::node::Node;
use layerfs_machine::route::{read_frame_within, write_frame, MAX_HELLO, PROTOCOL};
use layerfs_protocol::sdk::SdkValue;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static NEXT: AtomicU64 = AtomicU64::new(0);
/// What a worker machine's worker error says instead of a fix: `machine
/// start` replaces it and closes the Sandboxes on the machine (#1662).
const REPLACE: &str = "no proven remedy (D6): `machine start` replaces a worker that does not answer or is of another build, and closes the Sandboxes on the machine; no proof test covers it here yet";
/// The whole budget of a probe whose worker says nothing.
const SHORT: Duration = Duration::from_millis(300);

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

/// A made home with a lima machine `vm1` recorded.
fn home() -> PathBuf {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let home =
        std::env::temp_dir().join(format!("layerfs-probe-worker-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    layerfs_home::disk::ensure(&home).unwrap();
    let record = SdkValue::map([
        ("name", t("vm1")),
        ("platform", t("lima")),
        ("vm_name", t("layerfs-0123456789abcdef-vm1")),
        ("state", t("running")),
    ]);
    write_entity(&paths::machine_record(&home, "vm1"), &record).unwrap();
    home
}

/// Worker `name`'s verdict within `budget`.
fn worker(home: &Path, name: &str, budget: Duration) -> Verdict {
    let node = Node::new(Id::new(Kind::Worker, name));
    let options = Options::default();
    let probe = Probe {
        home,
        node: &node,
        options: &options,
        deadline: Instant::now() + budget,
    };
    let found = probe::probe(&probe);
    match found.status {
        Status::Ok => assert_eq!(found.evidence, SdkValue::Null),
        Status::NotChecked => assert!(
            found.reason.is_some() != found.blocked_by.is_some(),
            "{found:?}"
        ),
        status => {
            let check = probe::check_of(found.check.unwrap()).unwrap();
            assert_eq!(check.kind, Kind::Worker, "{found:?}");
            assert!(check.statuses.contains(&status), "{found:?}");
            assert_ne!(found.evidence, SdkValue::Null, "{found:?}");
            if status == Status::Error {
                assert!(
                    found.remedy.is_none() && found.no_fix_reason.is_some(),
                    "{found:?}"
                );
            }
        }
    }
    assert!(!format!("{found:?}").contains("test-secret"), "{found:?}");
    found
}

fn is(found: &Verdict, status: Status, check: &str) {
    assert_eq!(
        (found.status, found.check),
        (status, Some(check)),
        "{found:?}"
    );
}

/// A stand-in worker for machine `vm1`, saved in its `worker.json`:
/// `answer` is this build's worker; `protocol` answers hello as another
/// build and takes no request; `version`, `refusal` and `silent` answer
/// the ping wrongly, refuse it or never answer it.
fn stand_in(home: &Path, mode: &'static str) -> std::thread::JoinHandle<()> {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let saved = SdkValue::map([
        ("address", t(&listener.local_addr().unwrap().to_string())),
        ("secret", t("test-secret")),
    ]);
    write_record(&paths::worker_record(home, "vm1"), &saved).unwrap();
    std::thread::spawn(move || {
        use std::io::Read;
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(1))
                }
                Err(error) => panic!("accept: {error}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let secret = read_frame_within(&mut stream, MAX_HELLO).unwrap().unwrap();
        assert_eq!(secret.get_text("secret"), Some("test-secret"));
        let protocol = match mode {
            "protocol" => PROTOCOL + 1,
            _ => PROTOCOL,
        };
        let hello = SdkValue::map([
            ("ready", SdkValue::Bool(true)),
            ("protocol", SdkValue::Int(protocol)),
        ]);
        write_frame(&mut stream, &hello).unwrap();
        if mode != "protocol" {
            let request = read_frame_within(&mut stream, MAX_HELLO).unwrap().unwrap();
            assert_eq!(request.get_text("op"), Some("worker.ping"));
            let version = match mode {
                "version" => "different-version",
                _ => env!("CARGO_PKG_VERSION"),
            };
            let answer = match mode {
                "answer" | "version" => Some(SdkValue::map([(
                    "value",
                    SdkValue::map([
                        ("kind", t("worker")),
                        ("pid", SdkValue::Int(42)),
                        ("version", t(version)),
                        ("free_disk", SdkValue::Int(1234)),
                    ]),
                )])),
                "refusal" => Some(SdkValue::map([(
                    "refused",
                    SdkValue::map([
                        ("code", t("Denied")),
                        ("message", t("owned fixture refusal")),
                    ]),
                )])),
                _ => None,
            };
            if let Some(answer) = answer {
                write_frame(&mut stream, &answer).unwrap();
            }
        }
        // no second request: the probe closes its connection
        assert_eq!(stream.read(&mut [0; 1]).unwrap_or(0), 0);
    })
}

#[test]
fn this_build_s_worker_is_ok() {
    let home = home();
    let server = stand_in(&home, "answer");
    assert_eq!(
        worker(&home, "vm1", probe::budget(Kind::Worker)),
        Verdict::ok()
    );
    server.join().unwrap();
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn no_saved_endpoint_is_worker_answer() {
    let home = home();
    let found = worker(&home, "vm1", probe::budget(Kind::Worker));
    is(&found, Status::Error, "worker.answer");
    assert_eq!(found.evidence.get_text("saved"), Some("absent"));
    // a worker.json with no address does not read
    let malformed = SdkValue::map([("address", t("malformed"))]);
    write_record(&paths::worker_record(&home, "vm1"), &malformed).unwrap();
    let found = worker(&home, "vm1", probe::budget(Kind::Worker));
    is(&found, Status::Error, "worker.answer");
    assert_eq!(found.evidence.get_text("saved"), Some("unreadable"));
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_stopped_machine_s_worker_is_blocked_by_its_machine_and_not_dialled() {
    let home = home();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let saved = SdkValue::map([
        ("address", t(&listener.local_addr().unwrap().to_string())),
        ("secret", t("test-secret")),
    ]);
    write_record(&paths::worker_record(&home, "vm1"), &saved).unwrap();
    let stopped = SdkValue::map([
        ("name", t("vm1")),
        ("platform", t("lima")),
        ("vm_name", t("layerfs-0123456789abcdef-vm1")),
        ("state", t("stopped")),
    ]);
    write_entity(&paths::machine_record(&home, "vm1"), &stopped).unwrap();
    let found = worker(&home, "vm1", probe::budget(Kind::Worker));
    let by = Blocked {
        by: Id::new(Kind::Machine, "vm1"),
        status: Status::Notice,
    };
    assert_eq!(found, Verdict::blocked(by), "{found:?}");
    assert_eq!(found.status, Status::NotChecked);
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_worker_that_does_not_listen_is_worker_answer() {
    let home = home();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    drop(listener);
    let saved = SdkValue::map([("address", t(&address)), ("secret", t("test-secret"))]);
    write_record(&paths::worker_record(&home, "vm1"), &saved).unwrap();
    let found = worker(&home, "vm1", probe::budget(Kind::Worker));
    is(&found, Status::Error, "worker.answer");
    assert!(found
        .message
        .as_deref()
        .unwrap()
        .starts_with("its worker does not answer"));
    assert!(found.evidence.get_text("code").is_some());
    assert_eq!(found.no_fix_reason.as_deref(), Some(REPLACE));
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn another_build_s_worker_is_worker_build() {
    let home = home();
    let server = stand_in(&home, "protocol");
    let found = worker(&home, "vm1", probe::budget(Kind::Worker));
    server.join().unwrap();
    is(&found, Status::Error, "worker.build");
    let said = found.evidence.get("worker").unwrap();
    assert_eq!(said.get_int("protocol"), Some(PROTOCOL + 1));
    assert_eq!(
        found.evidence.get("expected").unwrap().get_int("protocol"),
        Some(PROTOCOL)
    );
    // `machine start` replaces it and closes the Sandboxes on the machine
    assert_eq!(found.no_fix_reason.as_deref(), Some(REPLACE));
    // a ping that names another version
    let server = stand_in(&home, "version");
    let found = worker(&home, "vm1", probe::budget(Kind::Worker));
    server.join().unwrap();
    is(&found, Status::Error, "worker.build");
    assert_eq!(
        found.evidence.get_text("version"),
        Some("different-version")
    );
    assert_eq!(found.no_fix_reason.as_deref(), Some(REPLACE));
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_refused_ping_is_worker_answer_and_a_lost_one_not_checked() {
    let home = home();
    let server = stand_in(&home, "refusal");
    let found = worker(&home, "vm1", probe::budget(Kind::Worker));
    server.join().unwrap();
    is(&found, Status::Error, "worker.answer");
    assert_eq!(found.evidence.get_text("code"), Some("Denied"));
    let server = stand_in(&home, "silent");
    let started = Instant::now();
    let found = worker(&home, "vm1", SHORT);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    server.join().unwrap();
    assert_eq!(found.status, Status::NotChecked, "{found:?}");
    assert!(
        matches!(found.reason, Some(Reason::Timeout | Reason::Lost)),
        "{found:?}"
    );
    assert_eq!(found.check, Some("worker.answer"));
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn no_time_left_is_not_checked_and_dials_nothing() {
    let home = home();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let saved = SdkValue::map([
        ("address", t(&listener.local_addr().unwrap().to_string())),
        ("secret", t("test-secret")),
    ]);
    write_record(&paths::worker_record(&home, "vm1"), &saved).unwrap();
    let found = worker(&home, "vm1", Duration::ZERO);
    assert_eq!(
        (found.status, found.reason),
        (Status::NotChecked, Some(Reason::Timeout))
    );
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    std::fs::remove_dir_all(home).unwrap();
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn the_host_worker_absent_is_ok_and_its_retained_records_a_notice() {
    let home = home();
    let host = layerfs_home::names::HOST_MACHINE;
    layerfs_machine::record::machine::MachineRecord::built_in(
        host,
        "0123456789abcdef0123456789abcdef",
    )
    .write(&home)
    .unwrap();
    // no worker listens: calls run directly
    assert_eq!(
        worker(&home, host, probe::budget(Kind::Worker)),
        Verdict::ok()
    );
    // a write outcome kept for a caller
    let dir = layerfs_store::admin::host_worker::retained::retained_dir(&home);
    layerfs_home::disk::private_dir(&dir).unwrap();
    let kept = SdkValue::map([("op", t("commit")), ("state", t("uncertain"))]);
    write_record(&dir.join("r1.json"), &kept).unwrap();
    let found = worker(&home, host, probe::budget(Kind::Worker));
    is(&found, Status::Notice, "worker.retained");
    assert_eq!(found.evidence.get_int("count"), Some(1));
    let Some(SdkValue::List(records)) = found.evidence.get("records") else {
        panic!("{found:?}")
    };
    assert_eq!(records[0].get_text("op"), Some("commit"));
    assert!(
        dir.join("r1.json").is_file(),
        "the probe removed the record"
    );
    std::fs::remove_dir_all(home).unwrap();
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn the_host_worker_s_error_says_machine_start_does_not_replace_it() {
    let home = home();
    let host = layerfs_home::names::HOST_MACHINE;
    layerfs_machine::record::machine::MachineRecord::built_in(
        host,
        "0123456789abcdef0123456789abcdef",
    )
    .write(&home)
    .unwrap();
    // a file where the control socket belongs is an unreachable endpoint
    let control = paths::host_worker_control(&home);
    std::fs::write(&control, b"").unwrap();
    std::fs::set_permissions(
        &control,
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .unwrap();
    let found = worker(&home, host, probe::budget(Kind::Worker));
    is(&found, Status::Error, "worker.answer");
    assert!(
        found.message.as_deref().unwrap().contains("not a socket"),
        "{found:?}"
    );
    // not the worker machines' remedy: `machine start` leaves a running host
    // worker as it is, and one of another build waits for its idle exit
    // (#1662)
    assert_eq!(
        found.no_fix_reason.as_deref(),
        Some("no proven remedy (D6): `machine start` does not replace a running host worker; one of another build is refused until its idle exit; no proof test covers it here yet")
    );
    std::fs::remove_dir_all(home).unwrap();
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn legacy_start_notes_do_not_affect_the_host_worker_probe() {
    let home = home();
    let host = layerfs_home::names::HOST_MACHINE;
    layerfs_machine::record::machine::MachineRecord::built_in(
        host,
        "0123456789abcdef0123456789abcdef",
    )
    .write(&home)
    .unwrap();
    let dir = paths::machine_dir(&home, host);
    write_record(
        &dir.join("worker-starting.json"),
        &SdkValue::map([("at", SdkValue::Int(1)), ("pid", SdkValue::Int(1))]),
    )
    .unwrap();
    write_record(
        &dir.join("worker-start-failed.json"),
        &SdkValue::map([
            ("at", SdkValue::Int(1)),
            ("by", t("worker")),
            ("launch", t("background")),
            ("pid", SdkValue::Int(1)),
            ("message", t("stand-in failure")),
        ]),
    )
    .unwrap();
    assert_eq!(
        worker(&home, host, probe::budget(Kind::Worker)),
        Verdict::ok()
    );
    std::fs::remove_dir_all(home).unwrap();
}
