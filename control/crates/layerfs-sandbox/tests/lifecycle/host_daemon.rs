//! The host environment's daemon of a Store is gone only when its exact
//! recorded process is proven gone. A live process, including a SIGSTOPped
//! one, keeps its Workspaces and overlays no matter what its endpoint does.
//! A gone daemon's Workspaces are closed (records removed, overlays
//! discarded, whatever they hold) by the Store's next placement or by a Store
//! call that finds the Store free, without dialling its endpoint.
//!
//! Nothing runs a real daemon: an ended `sleep` stands for a gone one's
//! process (a running `sleep` for a live one's). The home records no Store
//! `docs`, so a placement that goes on to start a daemon stops at the Store
//! (`NoSuchStore`), after anything it closed.
#![cfg(any(target_os = "linux", target_os = "macos"))]
use layerfs_home::disk::{self, paths, write_record};
use layerfs_home::names::{HOST_ENVIRONMENT, HOST_MACHINE};
use layerfs_os::process::LocalProcess;
use layerfs_protocol::daemon::{
    Answer, Call, DaemonBuild, DaemonPhase, DaemonStatus, Reply, Request, StoreSession,
};
use layerfs_protocol::duplex;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::record::{built_ins, discovery, DaemonRecord, Local, WorkspaceRecord};
use layerfs_sandbox::route::daemon::channel::pool::{Controls, Dial};
use layerfs_sandbox::route::machine::Host;
use layerfs_sandbox::route::place::ProcessState;
use layerfs_sandbox::status::inventory;
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const CLIENT_PRIVATE: [u8; 32] = [2; 32];
const DAEMON_INSTANCE: [u8; 32] = [3; 32];

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

/// A process that has ended, as a record of it names it.
fn ended() -> LocalProcess {
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let seen = LocalProcess::observe(child.id()).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    seen
}

/// A native record named `name` in `directory`, of `process` on `port`.
fn local(name: &str, directory: &Path, process: Option<(LocalProcess, u16)>) -> DaemonRecord {
    DaemonRecord::local(Local {
        platform: "mac".to_owned(),
        name: name.to_owned(),
        container: "ab".repeat(32),
        runtime: "process",
        uid: layerfs_home::lock::flock::euid(),
        gid: layerfs_home::lock::flock::egid(),
        directory: directory.display().to_string(),
        port: process.map(|(_, port)| port),
        process: process.map(|(p, _)| (p.pid, p.start, format!("{:032x}", p.boot.unwrap()))),
        image: "local".to_owned(),
        labels: Vec::new(),
        network: None,
    })
}

/// A home of the tests below.
struct Fixture {
    home: PathBuf,
    host: Host,
    /// The host folder `sandbox/host/`.
    folder: PathBuf,
    /// The daemon's run folder `run/<env>/daemon/docs/`.
    run: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

/// An open home whose host environment records a daemon of Store `docs`
/// (run by an ended process, on `port`), with Workspace `w` of it
/// (namespace 1) recorded and the daemon's overlay of it holding a change
/// no Commit took. With `endpoint`, the daemon's keys name it.
fn fixture(tag: &str, endpoint: Option<SocketAddr>) -> Fixture {
    let home = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("lfs-hostd-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    disk::private_dir(&home).unwrap();
    disk::ensure(&home).unwrap();
    let host =
        layerfs_sandbox::lifecycle::force_remove::local_host(&home, HOST_ENVIRONMENT).unwrap();
    let given =
        layerfs_sandbox::lifecycle::serve::sandbox_name(host.deploy(), HOST_ENVIRONMENT).unwrap();
    let env = paths::run_root(&home).join(&given);
    let run = env.join("daemon").join("docs");
    std::fs::create_dir_all(&run).unwrap();
    write_record(
        &paths::sandbox_record(&home, HOST_ENVIRONMENT),
        &SdkValue::map([
            ("layout", SdkValue::Int(5)),
            ("name", t(HOST_ENVIRONMENT)),
            ("machine", t(HOST_MACHINE)),
            ("id", t(HOST_ENVIRONMENT)),
            ("environment", local(&given, &env, None).to_record()),
            (
                "daemons",
                SdkValue::List(vec![SdkValue::map([
                    ("store", t("docs")),
                    ("state", t("started")),
                ])]),
            ),
        ]),
    )
    .unwrap();
    let folder = paths::sandbox_dir(&home, HOST_ENVIRONMENT);
    let records = discovery::daemon_dir(&folder, "docs");
    disk::private_dir(records.parent().unwrap()).unwrap();
    disk::private_dir(&records).unwrap();
    let port = endpoint.map_or(9, |endpoint| endpoint.port());
    write_record(
        &records.join("record.json"),
        &local(&given, &run, Some((ended(), port)))
            .of_store("docs", 4)
            .to_record(),
    )
    .unwrap();
    if let Some(endpoint) = endpoint {
        layerfs_home::secret::keys::save_daemon_keys(
            &records,
            &SdkValue::map([
                ("endpoint", t(&endpoint.to_string())),
                ("secret", SdkValue::Bytes(CLIENT_PRIVATE.to_vec())),
                ("peer", SdkValue::Bytes(vec![4; 32])),
                ("instance", SdkValue::Bytes(DAEMON_INSTANCE.to_vec())),
            ]),
        )
        .unwrap();
    }
    let workspaces = folder.join("workspace");
    std::fs::create_dir_all(&workspaces).unwrap();
    let point = home.join("w");
    std::fs::create_dir_all(&point).unwrap();
    let id = format!("{:064x}", 1);
    WorkspaceRecord::mounted(
        id.clone(),
        Some("w"),
        ("api", "docs"),
        ("main", point.to_str().unwrap()),
        1,
    )
    .write(&workspaces.join(format!("{id}.json")))
    .unwrap();
    let overlay = run.join("overlay").join("1.sqlite");
    std::fs::create_dir_all(overlay.parent().unwrap()).unwrap();
    std::fs::write(&overlay, b"a change no Commit took").unwrap();
    let host = Host {
        store: "docs".to_owned(),
        ..host
    };
    Fixture {
        home,
        host,
        folder,
        run,
    }
}

/// The names of the Workspace records left in host folder `folder`.
fn left(folder: &Path) -> Vec<String> {
    (discovery::workspaces(folder).unwrap().into_iter())
        .filter_map(|(_, record)| record.name().map(str::to_owned))
        .collect()
}

fn place(fixture: &Fixture, force: bool) -> Result<bool, SdkRefusal> {
    layerfs_sandbox::route::place::place(&fixture.host, 4, force).map(|(_, started)| started)
}

/// Whether the daemon and its Workspaces were closed: no Workspace record,
/// no overlay, no daemon record left.
fn closed(fixture: &Fixture) -> bool {
    left(&fixture.folder).is_empty()
        && !fixture.run.join("overlay").join("1.sqlite").exists()
        && discovery::daemon_record(&fixture.folder, "docs")
            .unwrap()
            .is_none()
}

#[test]
fn a_live_daemon_where_nothing_listens_is_not_gone_or_reclaimed() {
    let nothing = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let fixture = fixture("silent-live", Some(nothing));
    let mut alive = running();
    record_process(
        &fixture,
        LocalProcess::observe(alive.id()).unwrap(),
        nothing,
    );
    let (process, _) = layerfs_sandbox::route::place::look(&fixture.folder, "docs").unwrap();
    assert_eq!(process, Some(ProcessState::Live));
    assert!(!built_ins::gone(&fixture.folder, "docs"));
    let refusal = place(&fixture, false).unwrap_err();
    assert_ne!(refusal.code, "NoSuchStore", "the live daemon was reclaimed");
    assert_eq!(left(&fixture.folder), ["w"]);
    assert!(fixture.run.join("overlay").join("1.sqlite").is_file());
    assert!(alive.try_wait().unwrap().is_none(), "it was signalled");
    let _ = alive.kill();
    let _ = alive.wait();
}

#[test]
fn a_daemon_with_no_keys_is_gone_and_closed_by_a_free_store_s_call() {
    let fixture = fixture("nokeys", None);
    assert!(built_ins::ended(&fixture.folder, "docs"));
    // a gone host daemon holds neither its Store nor its machine
    assert!(inventory::sandboxes_of_store(&fixture.home, "docs")
        .unwrap()
        .is_empty());
    let on = inventory::sandboxes_on(&fixture.home, HOST_MACHINE).unwrap();
    assert!(!on.contains(&HOST_ENVIRONMENT.to_owned()), "{on:?}");
    // the Store call goes through, closing it with its Workspaces
    inventory::store_idle(&fixture.home, "docs").unwrap();
    assert!(closed(&fixture));
    let recorded =
        std::fs::read_to_string(paths::sandbox_record(&fixture.home, HOST_ENVIRONMENT)).unwrap();
    assert!(!recorded.contains("\"docs\""), "{recorded}");
    assert!(!fixture.run.exists());
    assert!(!discovery::daemon_dir(&fixture.folder, "docs").exists());
}

/// Legacy leftovers (unknown run-root folders, a retired Sandbox folder,
/// unreadable Sandbox and Workspace records) are skipped by a placement and
/// by the Store calls: never refused for, never deleted.
#[test]
fn junk_is_skipped_never_refused_never_deleted() {
    let nothing = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let fixture = fixture("junk", Some(nothing));
    let junk = [
        paths::run_root(&fixture.home).join("saved-1-home"),
        fixture
            .home
            .join("machine")
            .join(HOST_MACHINE)
            .join("sandbox-retired"),
        paths::sandbox_dir(&fixture.home, "orphan"),
    ];
    for folder in &junk {
        std::fs::create_dir_all(folder).unwrap();
        std::fs::write(folder.join("left.txt"), b"left").unwrap();
    }
    // an unreadable Sandbox record and an unreadable Workspace record
    let bad_sandbox = paths::sandbox_record(&fixture.home, "broken");
    std::fs::create_dir_all(bad_sandbox.parent().unwrap()).unwrap();
    std::fs::write(&bad_sandbox, b"{ not json").unwrap();
    let bad_workspace = fixture
        .folder
        .join("workspace")
        .join(format!("{:064x}.json", 9));
    std::fs::write(&bad_workspace, b"{ not json").unwrap();
    let refusal = place(&fixture, false).unwrap_err();
    assert!(
        !matches!(refusal.code.as_str(), "Busy" | "InUse" | "Dirty"),
        "{refusal:?}"
    );
    assert!(closed(&fixture));
    for folder in &junk {
        assert!(folder.join("left.txt").is_file(), "{}", folder.display());
    }
    assert!(bad_sandbox.is_file() && bad_workspace.is_file());
}

/// A running process standing for a busy daemon's: `sleep`, killed by the
/// test (or by a forced placement, which ends it as a daemon is ended).
fn running() -> std::process::Child {
    std::process::Command::new("/bin/sleep")
        .arg("60")
        .spawn()
        .unwrap()
}

/// Review F2: the close of a daemon looks at its recorded process before it
/// touches anything. A pid that now names another process (another start
/// time) means the recorded daemon is gone: it is closed with its
/// Workspaces, and the process under its id is never signalled. A process
/// that cannot be read at all (here a record with no port, which no reopen
/// admits) may still be the daemon: the close is refused `Busy`, naming its
/// pid, and nothing is cleared, ended or deleted.
#[test]
fn a_reused_pid_is_reclaimed_and_an_unreadable_process_refuses_busy() {
    let nothing = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let reclaim = layerfs_sandbox::lifecycle::serve::reclaim_daemon;
    // a live process under the recorded pid that is not the recorded one
    let reused = fixture("reused", Some(nothing));
    let mut other = running();
    let mut seen = LocalProcess::observe(other.id()).unwrap();
    seen.start = seen.start.wrapping_add(1);
    record_process(&reused, seen, nothing);
    reclaim(&reused.host, "docs").unwrap();
    assert!(closed(&reused), "{:?}", left(&reused.folder));
    assert!(!reused.run.exists());
    assert!(other.try_wait().unwrap().is_none(), "it was signalled");
    let _ = other.kill();
    let _ = other.wait();
    // a process no reopen can read
    let unreadable = fixture("unreadable", Some(nothing));
    let mut alive = running();
    let seen = LocalProcess::observe(alive.id()).unwrap();
    record_process_on(&unreadable, seen, 0);
    let refusal = reclaim(&unreadable.host, "docs").unwrap_err();
    assert_eq!(refusal.code, "Busy", "{refusal:?}");
    assert!(
        refusal.message.contains(&format!("pid {}", seen.pid)),
        "{refusal:?}"
    );
    assert_eq!(left(&unreadable.folder), ["w"]);
    assert!(unreadable.run.join("overlay").join("1.sqlite").is_file());
    assert!(discovery::daemon_record(&unreadable.folder, "docs")
        .unwrap()
        .is_some());
    assert!(alive.try_wait().unwrap().is_none(), "it was signalled");
    let _ = alive.kill();
    let _ = alive.wait();
}

/// Records `process` on `endpoint` as the fixture's daemon's.
fn record_process(fixture: &Fixture, process: LocalProcess, endpoint: SocketAddr) {
    record_process_on(fixture, process, endpoint.port());
}

/// Records `process` on loopback port `port` as the fixture's daemon's.
fn record_process_on(fixture: &Fixture, process: LocalProcess, port: u16) {
    let records = discovery::daemon_dir(&fixture.folder, "docs");
    let given = discovery::daemon_record(&fixture.folder, "docs")
        .unwrap()
        .unwrap()
        .name()
        .unwrap()
        .to_owned();
    write_record(
        &records.join("record.json"),
        &local(&given, &fixture.run, Some((process, port)))
            .of_store("docs", 4)
            .to_record(),
    )
    .unwrap();
}

/// What an operation failure of a live daemon must keep.
fn assert_kept(fixture: &Fixture) {
    assert_eq!(left(&fixture.folder), ["w"]);
    assert!(fixture.run.join("overlay").join("1.sqlite").is_file());
    assert!(discovery::daemon_record(&fixture.folder, "docs")
        .unwrap()
        .is_some());
    assert!(!built_ins::gone(&fixture.folder, "docs"));
}

#[test]
fn force_closes_a_live_daemon_that_cannot_serve_an_operation() {
    let nothing = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let fixture = fixture("force-live", Some(nothing));
    let mut alive = running();
    let process = LocalProcess::observe(alive.id()).unwrap();
    record_process(&fixture, process, nothing);
    place(&fixture, false).unwrap_err();
    assert_kept(&fixture);
    place(&fixture, true).unwrap_err();
    assert!(closed(&fixture));
    let _ = alive.wait();
    assert!(process.gone());
}

#[test]
fn a_namespaces_daemon_uses_the_same_exact_process_evidence() {
    let fixture = fixture("namespaces-gone", None);
    let path = discovery::daemon_dir(&fixture.folder, "docs").join("record.json");
    let mut value = discovery::daemon_record(&fixture.folder, "docs")
        .unwrap()
        .unwrap()
        .to_record();
    let SdkValue::Map(fields) = &mut value else {
        panic!("daemon record is a map")
    };
    let runtime = fields
        .iter_mut()
        .find(|(name, _)| name == "runtime")
        .expect("daemon runtime");
    runtime.1 = t("namespaces");
    write_record(&path, &value).unwrap();
    let (process, _) = layerfs_sandbox::route::place::look(&fixture.folder, "docs").unwrap();
    assert_eq!(process, Some(ProcessState::Gone));
}

#[test]
fn a_gone_process_is_reclaimed_by_placement_without_dialling() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let made = connections.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            if stream.is_ok() {
                made.fetch_add(1, Ordering::SeqCst);
            }
        }
    });
    let fixture = fixture("gone-no-dial", Some(endpoint));
    place(&fixture, false).unwrap_err();
    assert!(closed(&fixture));
    assert_eq!(connections.load(Ordering::SeqCst), 0);
}

#[test]
fn a_stopped_live_process_is_kept_by_look_placement_and_orphan_cleanup() {
    use nix::sys::signal::{kill, Signal};
    use nix::unistd::Pid;
    let nothing = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let fixture = fixture("stopped", Some(nothing));
    let mut alive = running();
    let process = LocalProcess::observe(alive.id()).unwrap();
    record_process(&fixture, process, nothing);
    kill(Pid::from_raw(alive.id() as i32), Signal::SIGSTOP).unwrap();
    assert!(process.alive());
    let (state, _) = layerfs_sandbox::route::place::look(&fixture.folder, "docs").unwrap();
    assert_eq!(state, Some(ProcessState::Live));
    place(&fixture, false).unwrap_err();
    assert_kept(&fixture);
    assert!(!discovery::forget_orphan(&fixture.host, "w").unwrap());
    assert_kept(&fixture);
    kill(Pid::from_raw(alive.id() as i32), Signal::SIGKILL).unwrap();
    alive.wait().unwrap();
}

#[test]
fn orphan_cleanup_reclaims_a_gone_process_without_dialling() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let made = connections.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            if stream.is_ok() {
                made.fetch_add(1, Ordering::SeqCst);
            }
        }
    });
    let fixture = fixture("orphan-no-dial", Some(endpoint));
    assert!(discovery::forget_orphan(&fixture.host, "w").unwrap());
    assert!(left(&fixture.folder).is_empty());
    assert!(!fixture.run.join("overlay").join("1.sqlite").exists());
    assert_eq!(connections.load(Ordering::SeqCst), 0);
}

/// A cached control connection whose daemon answers Hello, then either
/// answers its registry count or refuses that operation.
fn cached_controls(held: Option<i64>) -> Controls {
    use std::net::TcpStream;
    fn serve(stream: TcpStream, held: Option<i64>) {
        let client = duplex::public_key(&CLIENT_PRIVATE).unwrap();
        let private = [1; 32];
        let Ok(mut channel) = duplex::accept(stream, &private, client) else {
            return;
        };
        while let Ok(bytes) = channel.receive.receive() {
            let Ok(call) = Call::decode(bytes) else { break };
            let reply = match call.request {
                Request::Hello(_) => Reply::Hello(DaemonStatus {
                    instance: DAEMON_INSTANCE,
                    phase: DaemonPhase::ControlReady,
                    overlay_sqlite: Some("3.51.0".to_owned()),
                    store_sqlite: Some("3.51.0".to_owned()),
                    store_session: StoreSession::Open,
                    build: DaemonBuild {
                        stamp: "unknown".to_owned(),
                        sha256: [0; 32],
                    },
                }),
                Request::Sdk(sdk) if sdk.method == "sandbox.doctor_workspaces" => match held {
                    Some(total) => Reply::Sdk(SdkValue::map([
                        ("total", SdkValue::Int(total)),
                        (
                            "workspaces",
                            SdkValue::List(
                                (0..total)
                                    .map(|n| {
                                        SdkValue::map([("workspace", t(&format!("{n:064x}")))])
                                    })
                                    .collect(),
                            ),
                        ),
                    ])),
                    None => Reply::SdkRefused(SdkRefusal {
                        code: "Busy".to_owned(),
                        message: "control registry admission busy".to_owned(),
                        detail: SdkValue::Null,
                    }),
                },
                _ => break,
            };
            if channel
                .send
                .send(&Answer { id: call.id, reply }.encode().unwrap())
                .is_err()
            {
                break;
            }
        }
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || serve(stream, held));
        }
    });
    let dial = Dial {
        endpoint,
        secret: CLIENT_PRIVATE,
        peer: duplex::public_key(&[1; 32]).unwrap(),
        instance: DAEMON_INSTANCE,
    };
    Controls::new(dial.open().unwrap(), dial)
}

fn cache_daemon(fixture: &Fixture, controls: Controls) {
    let value = discovery::daemon_record(&fixture.folder, "docs")
        .unwrap()
        .unwrap();
    let daemon =
        layerfs_sandbox::record::reopen::recorded_daemon(&fixture.host, HOST_ENVIRONMENT, &value)
            .unwrap()
            .stopped();
    let state = Arc::new(layerfs_sandbox::lifecycle::registry::SandboxState {
        id: HOST_ENVIRONMENT.to_owned(),
        store: "docs".to_owned(),
        name: value.name().unwrap().to_owned(),
        directory: fixture.folder.clone(),
        runtime: None,
        daemon: Some(Box::new(daemon)),
        workspaces: 4,
        identity: layerfs_sandbox::CommandIdentity {
            uid: layerfs_home::lock::flock::euid(),
            gid: layerfs_home::lock::flock::egid(),
        },
        controls,
        mounts: Default::default(),
    });
    layerfs_sandbox::lifecycle::registry::SANDBOXES
        .lock()
        .unwrap()
        .insert((fixture.folder.clone(), "docs".to_owned()), state);
}

#[test]
fn cached_stopped_daemon_without_records_refuses_nonforce_close() {
    use nix::sys::signal::{kill, Signal};
    use nix::unistd::Pid;
    let nothing = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let fixture = fixture("cached-stopped-empty", Some(nothing));
    std::fs::remove_dir_all(fixture.folder.join("workspace")).unwrap();
    let mut alive = running();
    let process = LocalProcess::observe(alive.id()).unwrap();
    record_process(&fixture, process, nothing);
    cache_daemon(&fixture, cached_controls(None));
    kill(Pid::from_raw(alive.id() as i32), Signal::SIGSTOP).unwrap();
    let refusal =
        layerfs_sandbox::lifecycle::serve::close(&fixture.host, false, &[], &NoDrain).unwrap_err();
    assert_eq!(refusal.code, "Busy", "{refusal:?}");
    assert!(process.alive());
    assert!(fixture.folder.exists());
    layerfs_sandbox::lifecycle::registry::forget(&fixture.folder).unwrap();
    kill(Pid::from_raw(alive.id() as i32), Signal::SIGKILL).unwrap();
    alive.wait().unwrap();
}

#[test]
fn a_binding_known_only_to_the_daemon_blocks_nonforce_close() {
    let nothing = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let fixture = fixture("daemon-only-binding", Some(nothing));
    std::fs::remove_dir_all(fixture.folder.join("workspace")).unwrap();
    let mut alive = running();
    let process = LocalProcess::observe(alive.id()).unwrap();
    record_process(&fixture, process, nothing);
    cache_daemon(&fixture, cached_controls(Some(1)));
    let refusal =
        layerfs_sandbox::lifecycle::serve::close(&fixture.host, false, &[], &NoDrain).unwrap_err();
    assert_eq!(refusal.code, "MountsActive", "{refusal:?}");
    assert!(process.alive());
    assert!(fixture.folder.exists());
    layerfs_sandbox::lifecycle::registry::forget(&fixture.folder).unwrap();
    alive.kill().unwrap();
    alive.wait().unwrap();
}

struct NoDrain;
impl layerfs_sandbox::lifecycle::serve::WorkspaceDrain for NoDrain {
    fn drain(&self, _: &Host, _: &str, _: &layerfs_store::data::project::record::discovery::Guard) {
    }
}

#[test]
fn close_never_reclaims_a_stopped_live_process() {
    use nix::sys::signal::{kill, Signal};
    use nix::unistd::Pid;
    let nothing = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let fixture = fixture("close-stopped", Some(nothing));
    let mut alive = running();
    let process = LocalProcess::observe(alive.id()).unwrap();
    record_process(&fixture, process, nothing);
    kill(Pid::from_raw(alive.id() as i32), Signal::SIGSTOP).unwrap();
    layerfs_sandbox::lifecycle::serve::close(&fixture.host, false, &[], &NoDrain).unwrap_err();
    assert_kept(&fixture);
    assert!(process.alive());
    kill(Pid::from_raw(alive.id() as i32), Signal::SIGKILL).unwrap();
    alive.wait().unwrap();
}

#[test]
fn cached_stopped_daemon_force_close_reports_undisclosed_bindings() {
    use nix::sys::signal::{kill, Signal};
    use nix::unistd::Pid;
    let nothing = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let fixture = fixture("cached-stopped-force", Some(nothing));
    std::fs::remove_dir_all(fixture.folder.join("workspace")).unwrap();
    let mut alive = running();
    let process = LocalProcess::observe(alive.id()).unwrap();
    record_process(&fixture, process, nothing);
    cache_daemon(&fixture, cached_controls(None));
    kill(Pid::from_raw(alive.id() as i32), Signal::SIGSTOP).unwrap();
    let answer =
        layerfs_sandbox::lifecycle::serve::close(&fixture.host, true, &[], &NoDrain).unwrap();
    let left = match answer.get("left") {
        Some(SdkValue::List(items)) => items,
        _ => panic!("close has no left list: {answer:?}"),
    };
    assert!(left.iter().any(|item| {
        matches!(item, SdkValue::Text(text) if text.contains("binding known") && text.contains("docs"))
    }), "{answer:?}");
    alive.wait().unwrap();
    assert!(process.gone());
}

#[test]
fn forced_close_reports_bindings_an_unreachable_live_daemon_could_not_disclose() {
    let nothing = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let fixture = fixture("force-close-unconfirmed", Some(nothing));
    std::fs::remove_dir_all(fixture.folder.join("workspace")).unwrap();
    let mut alive = running();
    let process = LocalProcess::observe(alive.id()).unwrap();
    record_process(&fixture, process, nothing);
    let answer =
        layerfs_sandbox::lifecycle::serve::close(&fixture.host, true, &[], &NoDrain).unwrap();
    let left = answer
        .get("left")
        .and_then(|left| match left {
            SdkValue::List(items) => Some(items),
            _ => None,
        })
        .unwrap();
    assert!(left.iter().any(|item| {
        matches!(item, SdkValue::Text(text) if text.contains("binding known") && text.contains("docs"))
    }), "{answer:?}");
    alive.wait().unwrap();
    assert!(process.gone());
}

#[test]
fn close_reclaims_a_gone_process_without_dialling() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let made = connections.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            if stream.is_ok() {
                made.fetch_add(1, Ordering::SeqCst);
            }
        }
    });
    let fixture = fixture("close-gone-no-dial", Some(endpoint));
    layerfs_sandbox::lifecycle::serve::close(&fixture.host, false, &[], &NoDrain).unwrap();
    assert!(!fixture.folder.exists());
    assert!(!fixture.run.exists());
    assert_eq!(connections.load(Ordering::SeqCst), 0);
}

#[test]
fn force_close_reports_a_binding_disclosed_only_by_the_daemon() {
    let nothing = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let fixture = fixture("disclosed-force", Some(nothing));
    std::fs::remove_dir_all(fixture.folder.join("workspace")).unwrap();
    let mut alive = running();
    let process = LocalProcess::observe(alive.id()).unwrap();
    record_process(&fixture, process, nothing);
    cache_daemon(&fixture, cached_controls(Some(1)));
    let answer =
        layerfs_sandbox::lifecycle::serve::close(&fixture.host, true, &[], &NoDrain).unwrap();
    let left = match answer.get("left") {
        Some(SdkValue::List(items)) => items,
        _ => panic!("close has no left list: {answer:?}"),
    };
    assert!(left.iter().any(|item| {
        matches!(item, SdkValue::Text(text) if text.contains("binding known") && text.contains("docs"))
    }), "{answer:?}");
    alive.wait().unwrap();
    assert!(process.gone());
}

#[cfg(target_os = "macos")]
struct StoppedChildGuard(std::process::Child);

#[cfg(target_os = "macos")]
impl Drop for StoppedChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// layerfs-project#472 comment 8154447276: a daemon that recorded
/// `kern.boottime` while this caller reads `kern.bootsessionuuid` in the same
/// boot. Guards the #1701/#1721 rule already on main (passes on unmodified
/// main; fails when `gone` treats an incomparable pair as another boot).
/// Note on the refusal code: after #1773 the non-force mount placement
/// (`route::place::place`) serves a live recorded daemon whose dials match
/// instead of returning `Busy`, while non-force `close` returns `Busy` when
/// the live daemon refuses registry admission; neither reclaims it.
#[cfg(target_os = "macos")]
#[test]
fn mixed_fallback_boot_record_keeps_live_daemon_and_refuses_busy() {
    use nix::sys::signal::{kill, Signal};
    use nix::unistd::Pid;

    let controls = cached_controls(None);
    let endpoint = controls.dial().endpoint;
    let fixture = fixture("mixed-fallback-live", Some(endpoint));
    let mut alive = StoppedChildGuard(running());
    let real = LocalProcess::observe(alive.0.id()).unwrap();
    assert!(
        real.boot.unwrap() > u64::MAX as u128,
        "macOS session boot id"
    );
    let recorded = LocalProcess {
        boot: Some(1_798_000_000_000_000),
        ..real
    };
    record_process(&fixture, recorded, endpoint);
    cache_daemon(&fixture, controls);
    kill(Pid::from_raw(alive.0.id() as i32), Signal::SIGSTOP).unwrap();

    let (state, _) = layerfs_sandbox::route::place::look(&fixture.folder, "docs").unwrap();
    assert_eq!(
        state,
        Some(ProcessState::Live),
        "fallback record taken for gone"
    );
    assert_eq!(
        recorded.signal(Signal::SIGTERM).unwrap_err().kind(),
        std::io::ErrorKind::InvalidData
    );

    // Non-force mount placement reuses the live recorded daemon.
    let placed = place(&fixture, false);
    assert!(placed.is_ok(), "{placed:?}");
    assert_kept(&fixture);
    assert_eq!(
        std::fs::read(fixture.run.join("overlay").join("1.sqlite")).unwrap(),
        b"a change no Commit took"
    );

    // Non-force close answers Busy for the still-live daemon and keeps every
    // record, overlay byte and the process itself.
    let refusal =
        layerfs_sandbox::lifecycle::serve::close(&fixture.host, false, &[], &NoDrain).unwrap_err();
    assert_eq!(refusal.code, "Busy", "{refusal:?}");
    assert_kept(&fixture);
    assert_eq!(
        std::fs::read(fixture.run.join("overlay").join("1.sqlite")).unwrap(),
        b"a change no Commit took"
    );
    assert!(std::fs::metadata(fixture.home.join("w")).unwrap().is_dir());
    assert!(
        alive.0.try_wait().unwrap().is_none(),
        "live daemon was signalled"
    );

    layerfs_sandbox::lifecycle::registry::forget(&fixture.folder).unwrap();
    kill(Pid::from_raw(alive.0.id() as i32), Signal::SIGKILL).unwrap();
    alive.0.wait().unwrap();
}

/// Distinct-UUID reboot control for the test above: two session ids differ,
/// so the recorded daemon is proven gone and reclaim closes its records and
/// overlays without signalling the process that holds its pid in this boot.
/// Passes on main with or without the mixed-id guard (it is the control).
#[cfg(target_os = "macos")]
#[test]
fn distinct_session_boot_record_reclaims_records_without_signalling_current_pid() {
    use nix::sys::signal::{kill, Signal};
    use nix::unistd::Pid;

    let nothing = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let fixture = fixture("distinct-session-record", Some(nothing));
    let mut alive = StoppedChildGuard(running());
    let real = LocalProcess::observe(alive.0.id()).unwrap();
    let other_session = LocalProcess {
        boot: Some((1u128 << 127) | 0x0123_4567_89ab_cdef),
        ..real
    };
    assert_ne!(other_session.boot, real.boot);
    assert!(layerfs_os::process::boots_comparable(
        other_session.boot.unwrap(),
        real.boot.unwrap()
    ));
    record_process(&fixture, other_session, nothing);
    kill(Pid::from_raw(alive.0.id() as i32), Signal::SIGSTOP).unwrap();

    let (state, _) = layerfs_sandbox::route::place::look(&fixture.folder, "docs").unwrap();
    assert_eq!(
        state,
        Some(ProcessState::Gone),
        "distinct session ids prove reboot"
    );
    layerfs_sandbox::lifecycle::serve::reclaim_daemon(&fixture.host, "docs").unwrap();
    assert!(closed(&fixture));
    let now = LocalProcess::observe(alive.0.id()).unwrap();
    assert!(now.alive());
    assert!(
        alive.0.try_wait().unwrap().is_none(),
        "reclaim signalled the reused pid"
    );

    layerfs_sandbox::lifecycle::registry::forget(&fixture.folder).unwrap();
    kill(Pid::from_raw(alive.0.id() as i32), Signal::SIGKILL).unwrap();
    alive.0.wait().unwrap();
}
