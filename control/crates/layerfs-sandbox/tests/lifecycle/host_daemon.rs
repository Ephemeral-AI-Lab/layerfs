//! The host environment's daemon of a Store (one-root §3.4, §3.4a). It is
//! gone only on a definitive answer from its recorded endpoint (one look):
//! nothing listens there, its keys or endpoint are not recorded, or another
//! incarnation answers; or no answer came and its recorded process is
//! proven gone. A gone daemon's Workspaces are closed (records removed,
//! overlays discarded, whatever they hold) by the Store's next placement or
//! by a Store call that finds the Store free, and nothing refuses because
//! an overlay holds changes. No answer in time, or a connection closed
//! before a Hello answered, is busy, never gone: the mount is refused
//! `Busy`, naming the daemon and its Workspaces, which are kept, unless
//! `force`, which ends it with them. One that answers is used when it runs
//! this call's build (the executable `deploy.daemon` names); one of another
//! build serving Workspaces refuses the mount `Busy`, naming them, unless
//! `force`; one serving none is ended. Legacy leftovers in the run root and
//! the host folder are skipped, never refused and never deleted.
//!
//! Nothing runs a real daemon: an ended `sleep` stands for a gone one's
//! process (a running `sleep` for a busy one's), and a stand-in on a
//! loopback port answers Hello as a daemon of a chosen build, or as another
//! incarnation, or never, or closes. The home records no Store `docs`, so
//! a placement that goes on to start a daemon stops at the Store
//! (`NoSuchStore`), after anything it closed.
#![cfg(target_os = "macos")]
use layerfs_home::disk::{self, paths, write_record};
use layerfs_home::names::{HOST_ENVIRONMENT, HOST_MACHINE};
use layerfs_os::process::LocalProcess;
use layerfs_protocol::daemon::{
    Answer, Call, DaemonPhase, DaemonStatus, Reply, Request, StoreSession,
};
use layerfs_protocol::duplex;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::record::{built_ins, discovery, DaemonRecord, Local, WorkspaceRecord};
use layerfs_sandbox::route::daemon::channel::pool::Heard;
use layerfs_sandbox::route::machine::Host;
use layerfs_sandbox::status::inventory;
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[path = "host_daemon_standin.rs"]
mod standin;
use standin::{build, closed, place, serve, serve_counted, stand_in, Says};

const CLIENT_PRIVATE: [u8; 32] = [2; 32];
const DAEMON_PRIVATE: [u8; 32] = [1; 32];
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
    /// The daemon file this call's host would start (`deploy.daemon`).
    daemon: PathBuf,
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
            ("layout", SdkValue::Int(4)),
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
                (
                    "peer",
                    SdkValue::Bytes(duplex::public_key(&DAEMON_PRIVATE).unwrap().to_vec()),
                ),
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
    // the daemon file beside "this CLI"
    let daemon = home.join("bin").join("layerfs-daemon");
    std::fs::create_dir_all(daemon.parent().unwrap()).unwrap();
    std::fs::write(&daemon, b"#!/bin/sh\nexit 1\n").unwrap();
    let mut host = Host {
        store: "docs".to_owned(),
        ..host
    };
    if let Some(deploy) = host.deploy.as_mut() {
        deploy.daemon = Some(daemon.display().to_string());
    }
    Fixture {
        home,
        host,
        folder,
        run,
        daemon,
    }
}

/// The names of the Workspace records left in host folder `folder`.
fn left(folder: &Path) -> Vec<String> {
    (discovery::workspaces(folder).unwrap().into_iter())
        .filter_map(|(_, record)| record.name().map(str::to_owned))
        .collect()
}

#[test]
fn a_daemon_where_nothing_listens_is_gone_and_its_workspaces_are_closed_by_a_placement() {
    // its keys name nothing that listens
    let nothing = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let fixture = fixture("silent", Some(nothing));
    // a daemon whose process still runs: nothing listening is gone anyway
    let mut alive = running();
    record_process(
        &fixture,
        LocalProcess::observe(alive.id()).unwrap(),
        nothing,
    );
    let heard = discovery::answer(&fixture.folder, "docs", Duration::from_secs(2)).unwrap();
    assert!(matches!(heard, Some(Heard::Gone(_))), "{heard:?}");
    assert!(built_ins::gone(&fixture.folder, "docs"));
    // a change no Commit took refuses nothing: no Busy, no InUse
    let refusal = place(&fixture, false).unwrap_err();
    assert!(
        !matches!(refusal.code.as_str(), "Busy" | "InUse" | "Dirty"),
        "{refusal:?}"
    );
    assert!(closed(&fixture), "{:?}", left(&fixture.folder));
    assert!(
        !fixture.run.exists(),
        "its run folder goes, every overlay in it"
    );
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

#[test]
fn a_daemon_of_another_build_serving_workspaces_refuses_the_mount_busy() {
    let endpoint = stand_in(Says::Build(build('a', None)));
    let fixture = fixture("busy", Some(endpoint));
    let refusal = place(&fixture, false).unwrap_err();
    assert_eq!(refusal.code, "Busy", "{refusal:?}");
    assert!(refusal.message.contains("host:w"), "{refusal:?}");
    assert!(
        refusal.message.contains("build aaaaaaaaaaaa"),
        "{refusal:?}"
    );
    assert!(refusal.message.contains("--force"), "{refusal:?}");
    let next = refusal.detail.get("next").unwrap();
    assert_eq!(
        next.get("workspaces"),
        Some(&SdkValue::List(vec![t("host:w")]))
    );
    // nothing was closed
    assert_eq!(left(&fixture.folder), ["w"]);
    assert!(fixture.run.join("overlay").join("1.sqlite").is_file());
}

#[test]
fn force_ends_a_daemon_of_another_build_with_its_workspaces() {
    let endpoint = stand_in(Says::Build(build('a', None)));
    let fixture = fixture("force", Some(endpoint));
    let refusal = place(&fixture, true).unwrap_err();
    assert_ne!(refusal.code, "Busy", "{refusal:?}");
    assert!(closed(&fixture));
}

#[test]
fn a_daemon_of_another_build_serving_none_is_ended() {
    let endpoint = stand_in(Says::Build(build('a', None)));
    let fixture = fixture("none", Some(endpoint));
    std::fs::remove_dir_all(fixture.folder.join("workspace")).unwrap();
    let refusal = place(&fixture, false).unwrap_err();
    assert_ne!(refusal.code, "Busy", "{refusal:?}");
    assert!(discovery::daemon_record(&fixture.folder, "docs")
        .unwrap()
        .is_none());
    assert!(!fixture.run.exists());
}

/// A daemon of an earlier build (its Hello names no build) or one answering
/// in bytes no build reads is another build, alive, never gone: serving a
/// Workspace, it refuses the mount `Busy` and nothing is closed.
#[test]
fn a_daemon_that_names_no_build_or_answers_unreadably_is_another_build() {
    for (tag, says) in [("earlier", Says::Earlier), ("unreadable", Says::Garbage)] {
        let endpoint = stand_in(says);
        let fixture = fixture(tag, Some(endpoint));
        let refusal = place(&fixture, false).unwrap_err();
        assert_eq!(refusal.code, "Busy", "{tag}: {refusal:?}");
        assert!(
            refusal.message.contains("cannot read"),
            "{tag}: {refusal:?}"
        );
        assert_eq!(left(&fixture.folder), ["w"]);
    }
}

/// A placement that finds this build's daemon answering takes its first
/// Hello connection into reopen: one connection, one Hello, no second.
#[test]
fn a_used_daemon_takes_one_hello_on_the_placement() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    let fixture = fixture("one-hello", Some(endpoint));
    let says = Says::Build(build('c', Some(&fixture.daemon)));
    let hellos = Arc::new(AtomicUsize::new(0));
    let counted = hellos.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let says = says.clone();
            let counted = counted.clone();
            std::thread::spawn(move || serve_counted(stream, &says, Some(&counted), true));
        }
    });
    assert_eq!(place(&fixture, false), Ok(false));
    assert_eq!(hellos.load(Ordering::SeqCst), 1);
    let _ = layerfs_sandbox::lifecycle::registry::forget(&fixture.folder);
}

#[test]
fn a_daemon_of_this_build_is_used() {
    // a stand-in answering as a daemon of the file `deploy.daemon` names
    let fixture = fixture_with_own_build("same");
    match place(&fixture, false) {
        Ok(started) => assert!(!started, "it is used, not started again"),
        // reopening it may refuse in this stand-in's home, but never ends it
        Err(refusal) => assert_ne!(refusal.code, "Busy", "{refusal:?}"),
    }
    assert_eq!(left(&fixture.folder), ["w"]);
    assert!(fixture.run.join("overlay").join("1.sqlite").is_file());
    assert!(discovery::daemon_record(&fixture.folder, "docs")
        .unwrap()
        .is_some());
}

/// A stand-in that answers as a daemon started from a byte-identical copy
/// of the daemon file `deploy.daemon` names, in another folder (another
/// path, inode and time): the same build, used; one started from a file
/// with one byte changed is another build, and serving a Workspace it
/// refuses the mount `Busy`.
#[test]
fn a_daemon_started_from_a_copy_is_this_build_and_one_byte_changed_is_another() {
    for (tag, change) in [("copy", false), ("changed", true)] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = listener.local_addr().unwrap();
        let fixture = fixture(tag, Some(endpoint));
        let elsewhere = fixture.home.join("elsewhere").join("bin");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let copy = elsewhere.join("layerfs-daemon");
        let mut bytes = std::fs::read(&fixture.daemon).unwrap();
        if change {
            bytes[0] ^= 1;
        }
        std::fs::write(&copy, &bytes).unwrap();
        let says = Says::Build(build('d', Some(&copy)));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let says = says.clone();
                std::thread::spawn(move || serve(stream, &says));
            }
        });
        match (change, place(&fixture, false)) {
            (false, Ok(started)) => assert!(!started, "it is used, not started again"),
            (false, Err(refusal)) => assert_ne!(refusal.code, "Busy", "{refusal:?}"),
            (true, Ok(_)) => panic!("another build was used"),
            (true, Err(refusal)) => {
                assert_eq!(refusal.code, "Busy", "{refusal:?}");
                assert!(refusal.message.contains("daemon sha256"), "{refusal:?}");
            }
        }
        assert_eq!(left(&fixture.folder), ["w"], "{tag}");
        assert!(
            fixture.run.join("overlay").join("1.sqlite").is_file(),
            "{tag}"
        );
    }
}

/// A fixture whose stand-in answers as a daemon of this host's build: the
/// file its `deploy.daemon` names.
fn fixture_with_own_build(tag: &str) -> Fixture {
    // the daemon file's identity is known once the fixture wrote it, and
    // the stand-in's port before: bind first, answer once the file exists
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    let fixture = fixture(tag, Some(endpoint));
    let says = Says::Build(build('c', Some(&fixture.daemon)));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let says = says.clone();
            std::thread::spawn(move || serve(stream, &says));
        }
    });
    fixture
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

/// A stand-in on a loopback port that admits connections and then never
/// answers (`hold`), or closes each one at once, before any handshake.
fn mute(hold: bool) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            if hold {
                held.push(stream);
            }
        }
    });
    endpoint
}

/// What a busy daemon's refusal and its kept state must show.
fn assert_busy_kept(fixture: &Fixture, refusal: &SdkRefusal) {
    assert_eq!(refusal.code, "Busy", "{refusal:?}");
    assert!(
        refusal.message.contains("this host's daemon of Store docs"),
        "{refusal:?}"
    );
    assert!(refusal.message.contains("host:w"), "{refusal:?}");
    assert!(refusal.message.contains("retry"), "{refusal:?}");
    assert!(refusal.message.contains("--force"), "{refusal:?}");
    assert!(refusal.detail.get_bool("unanswered"), "{refusal:?}");
    let next = refusal.detail.get("next").unwrap();
    assert_eq!(
        next.get("workspaces"),
        Some(&SdkValue::List(vec![t("host:w")]))
    );
    // its Workspaces, overlays and records are untouched
    assert_eq!(left(&fixture.folder), ["w"]);
    assert!(fixture.run.join("overlay").join("1.sqlite").is_file());
    assert!(discovery::daemon_record(&fixture.folder, "docs")
        .unwrap()
        .is_some());
    assert!(!built_ins::gone(&fixture.folder, "docs"));
}

#[test]
fn a_daemon_that_does_not_answer_in_time_is_busy_and_its_workspaces_are_kept() {
    let endpoint = mute(true);
    let fixture = fixture("timeout", Some(endpoint));
    let mut alive = running();
    record_process(
        &fixture,
        LocalProcess::observe(alive.id()).unwrap(),
        endpoint,
    );
    let heard = discovery::answer(&fixture.folder, "docs", Duration::from_millis(500)).unwrap();
    assert!(matches!(heard, Some(Heard::Busy(_))), "{heard:?}");
    // the placement's own look waits its full time, then refuses
    let refusal = place(&fixture, false).unwrap_err();
    assert_busy_kept(&fixture, &refusal);
    // a busy host daemon holds its Store
    assert_eq!(
        inventory::sandboxes_of_store(&fixture.home, "docs").unwrap(),
        [HOST_ENVIRONMENT]
    );
    let _ = alive.kill();
    let _ = alive.wait();
}

#[test]
fn a_daemon_that_closes_before_a_hello_is_busy_and_force_closes_it() {
    let endpoint = mute(false);
    let fixture = fixture("closes", Some(endpoint));
    let mut alive = running();
    let process = LocalProcess::observe(alive.id()).unwrap();
    record_process(&fixture, process, endpoint);
    let heard = discovery::answer(&fixture.folder, "docs", Duration::from_secs(2)).unwrap();
    assert!(matches!(heard, Some(Heard::Busy(_))), "{heard:?}");
    let refusal = place(&fixture, false).unwrap_err();
    assert_busy_kept(&fixture, &refusal);
    // --force ends it (its exact process) and closes its Workspaces
    let refusal = place(&fixture, true).unwrap_err();
    assert_ne!(refusal.code, "Busy", "{refusal:?}");
    assert!(closed(&fixture));
    let _ = alive.kill();
    let _ = alive.wait();
    assert!(process.gone());
}

#[test]
fn no_answer_from_a_daemon_whose_process_is_gone_is_gone() {
    // the fixture's recorded process has ended
    let endpoint = mute(false);
    let fixture = fixture("closed-dead", Some(endpoint));
    let heard = discovery::answer(&fixture.folder, "docs", Duration::from_secs(2)).unwrap();
    assert!(matches!(heard, Some(Heard::Gone(_))), "{heard:?}");
    let refusal = place(&fixture, false).unwrap_err();
    assert_ne!(refusal.code, "Busy", "{refusal:?}");
    assert!(closed(&fixture));
}

#[test]
fn another_identity_on_the_endpoint_is_gone_and_replaced() {
    for (tag, says) in [
        ("instance", Says::Instance([7; 32])),
        ("stale", Says::Stale),
    ] {
        let endpoint = stand_in(says);
        let fixture = fixture(tag, Some(endpoint));
        let mut alive = running();
        record_process(
            &fixture,
            LocalProcess::observe(alive.id()).unwrap(),
            endpoint,
        );
        let heard = discovery::answer(&fixture.folder, "docs", Duration::from_secs(2)).unwrap();
        assert!(matches!(heard, Some(Heard::Gone(_))), "{tag}: {heard:?}");
        let refusal = place(&fixture, false).unwrap_err();
        assert_ne!(refusal.code, "Busy", "{tag}: {refusal:?}");
        assert!(closed(&fixture), "{tag}");
        let _ = alive.kill();
        let _ = alive.wait();
    }
    // a process that is no daemon at all, writing what no handshake reads
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            use std::io::{Read, Write};
            // it reads what it is sent, answers, and keeps the connection
            let _ = stream.read(&mut [0; 512]);
            let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(5));
                drop(stream);
            });
        }
    });
    let fixture = fixture("http", Some(endpoint));
    let mut alive = running();
    record_process(
        &fixture,
        LocalProcess::observe(alive.id()).unwrap(),
        endpoint,
    );
    let heard = discovery::answer(&fixture.folder, "docs", Duration::from_secs(2)).unwrap();
    assert!(matches!(heard, Some(Heard::Gone(_))), "{heard:?}");
    let _ = alive.kill();
    let _ = alive.wait();
}

#[test]
fn a_daemon_that_exits_after_the_first_hello_is_gone_and_reclaimed() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    let fixture = fixture("exit-after-hello", Some(endpoint));
    let build = build('c', Some(&fixture.daemon));
    let hellos = Arc::new(AtomicUsize::new(0));
    let counted = hellos.clone();
    std::thread::spawn(move || {
        let stream = listener.incoming().next().unwrap().unwrap();
        let Ok(mut channel) = duplex::accept(
            stream,
            &DAEMON_PRIVATE,
            duplex::public_key(&CLIENT_PRIVATE).unwrap(),
        ) else {
            return;
        };
        let Ok(bytes) = channel.receive.receive() else {
            return;
        };
        let Ok(call) = Call::decode(bytes) else {
            return;
        };
        assert!(matches!(call.request, Request::Hello(_)));
        counted.fetch_add(1, Ordering::SeqCst);
        let reply = Reply::Hello(DaemonStatus {
            instance: DAEMON_INSTANCE,
            phase: DaemonPhase::ControlReady,
            overlay_sqlite: Some("3.51.0".into()),
            store_sqlite: Some("3.51.0".into()),
            store_session: StoreSession::Open,
            build,
        });
        channel
            .send
            .send(&Answer { id: call.id, reply }.encode().unwrap())
            .unwrap();
        drop(channel);
    });
    let result = place(&fixture, false);
    let left = left(&fixture.folder);
    let daemon_left = discovery::daemon_record(&fixture.folder, "docs")
        .unwrap()
        .is_some();
    println!(
        "result={result:?} left={left:?} daemon_left={daemon_left} hellos={}",
        hellos.load(Ordering::SeqCst)
    );
    let refusal = result.expect_err("this home has no Store to start a replacement from");
    assert_eq!(
        refusal.code, "NoSuchStore",
        "a daemon gone after Hello must be reclaimed before replacement reaches the Store: {refusal:?}"
    );
    assert!(
        left.is_empty(),
        "gone daemon's Workspace was retained: {left:?}"
    );
    assert!(!daemon_left, "gone daemon's record was retained");
    assert_eq!(hellos.load(Ordering::SeqCst), 1);
}

#[test]
fn a_live_daemon_that_drops_status_after_hello_preserves_unknown_outcome() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    let fixture = fixture("live-drop-status", Some(endpoint));
    let says = Says::Build(build('c', Some(&fixture.daemon)));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let says = says.clone();
            std::thread::spawn(move || serve_counted(stream, &says, None, false));
        }
    });
    let mut alive = running();
    let process = LocalProcess::observe(alive.id()).unwrap();
    record_process(&fixture, process, endpoint);
    let refusal = place(&fixture, false).unwrap_err();
    assert_eq!(refusal.code, "Unavailable", "{refusal:?}");
    assert_eq!(refusal.detail.get_text("outcome"), Some("unknown"));
    assert!(refusal.detail.get_bool("attempted"));
    assert_eq!(left(&fixture.folder), ["w"]);
    assert!(discovery::daemon_record(&fixture.folder, "docs")
        .unwrap()
        .is_some());
    let _ = alive.kill();
    let _ = alive.wait();
}

#[derive(Clone, Copy)]
enum SlowSecond {
    Hello,
    EndSession,
}

#[test]
fn slow_second_hello_preserves_unknown_without_replaying_status() {
    slow_second(SlowSecond::Hello);
}

#[test]
fn slow_end_session_does_not_make_placement_outlive_its_bound() {
    slow_second(SlowSecond::EndSession);
}

/// The first kept connection answers Hello, then drops one Status. A second
/// connection is live but slow at the named stage. Placement must retain the
/// original Status custody, send Status once, and stay inside its own bound.
fn slow_second(slow: SlowSecond) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    let fixture = fixture(
        match slow {
            SlowSecond::Hello => "slow-second-hello",
            SlowSecond::EndSession => "slow-end-session",
        },
        Some(endpoint),
    );
    let build = build('c', Some(&fixture.daemon));
    let hellos = Arc::new(AtomicUsize::new(0));
    let statuses = Arc::new(AtomicUsize::new(0));
    let endings = Arc::new(AtomicUsize::new(0));
    let (server_hellos, server_statuses, server_endings) =
        (hellos.clone(), statuses.clone(), endings.clone());
    std::thread::spawn(move || {
        for (index, stream) in listener.incoming().enumerate() {
            let Ok(stream) = stream else { continue };
            let Ok(mut channel) = duplex::accept(
                stream,
                &DAEMON_PRIVATE,
                duplex::public_key(&CLIENT_PRIVATE).unwrap(),
            ) else {
                return;
            };
            loop {
                let Ok(bytes) = channel.receive.receive() else {
                    break;
                };
                let Ok(call) = Call::decode(bytes) else {
                    break;
                };
                match call.request {
                    Request::Hello(_) => {
                        server_hellos.fetch_add(1, Ordering::SeqCst);
                        if index > 0 && matches!(slow, SlowSecond::Hello) {
                            std::thread::sleep(Duration::from_secs(30));
                            break;
                        }
                        let reply = Reply::Hello(DaemonStatus {
                            instance: DAEMON_INSTANCE,
                            phase: DaemonPhase::ControlReady,
                            overlay_sqlite: Some("3.51.0".into()),
                            store_sqlite: Some("3.51.0".into()),
                            store_session: StoreSession::Open,
                            build: build.clone(),
                        });
                        if channel
                            .send
                            .send(&Answer { id: call.id, reply }.encode().unwrap())
                            .is_err()
                        {
                            break;
                        }
                    }
                    Request::Status(_) if index == 0 => {
                        server_statuses.fetch_add(1, Ordering::SeqCst);
                        drop(channel);
                        break;
                    }
                    Request::EndSession if index > 0 => {
                        server_endings.fetch_add(1, Ordering::SeqCst);
                        if matches!(slow, SlowSecond::EndSession) {
                            std::thread::sleep(Duration::from_secs(30));
                        }
                        break;
                    }
                    _ => break,
                }
            }
        }
    });
    let mut alive = running();
    let process = LocalProcess::observe(alive.id()).unwrap();
    record_process(&fixture, process, endpoint);
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        let result = place(&fixture, false);
        let left = left(&fixture.folder);
        let daemon_left = discovery::daemon_record(&fixture.folder, "docs")
            .unwrap()
            .is_some();
        let _ = send.send((result, left, daemon_left));
    });
    let received = receive.recv_timeout(Duration::from_secs(8));
    let _ = alive.kill();
    let _ = alive.wait();
    println!(
        "returned={} hellos={} statuses={} end_sessions={}",
        received.is_ok(),
        hellos.load(Ordering::SeqCst),
        statuses.load(Ordering::SeqCst),
        endings.load(Ordering::SeqCst)
    );
    assert_eq!(statuses.load(Ordering::SeqCst), 1, "Status was replayed");
    let (result, left, daemon_left) = received.unwrap_or_else(|_| {
        panic!("placement did not return within 8 s after the second connection became slow")
    });
    assert_eq!(hellos.load(Ordering::SeqCst), 2, "expected two Hellos");
    assert_eq!(
        endings.load(Ordering::SeqCst),
        usize::from(matches!(slow, SlowSecond::EndSession)),
        "unexpected EndSession count"
    );
    let refusal = result.expect_err("a daemon with an unanswered Status cannot be reopened");
    assert_eq!(refusal.code, "Unavailable", "{refusal:?}");
    assert_eq!(refusal.detail.get_text("outcome"), Some("unknown"));
    assert!(refusal.detail.get_bool("attempted"));
    assert_eq!(left, ["w"]);
    assert!(daemon_left);
}

/// A stand-in of another build answers Hello (so `answer_kept` returns a
/// kept control whose socket I/O timeouts were cleared), then neither replies
/// to `EndSession` nor closes the connection. Dropping that kept control must
/// stay bounded by `SESSION_END` instead of hanging forever.
#[test]
fn slow_end_session_on_kept_another_build_does_not_hang_placement() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    let fixture = fixture("slow-kept-another-build", Some(endpoint));
    let other_build = build('a', None);
    let hellos = Arc::new(AtomicUsize::new(0));
    let endings = Arc::new(AtomicUsize::new(0));
    let (server_hellos, server_endings) = (hellos.clone(), endings.clone());
    let (release_tx, release_rx) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        let Some(Ok(stream)) = listener.incoming().next() else {
            return;
        };
        let Ok(mut channel) = duplex::accept(
            stream,
            &DAEMON_PRIVATE,
            duplex::public_key(&CLIENT_PRIVATE).unwrap(),
        ) else {
            return;
        };
        loop {
            let Ok(bytes) = channel.receive.receive() else {
                break;
            };
            let Ok(call) = Call::decode(bytes) else {
                break;
            };
            match call.request {
                Request::Hello(_) => {
                    server_hellos.fetch_add(1, Ordering::SeqCst);
                    let reply = Reply::Hello(DaemonStatus {
                        instance: DAEMON_INSTANCE,
                        phase: DaemonPhase::ControlReady,
                        overlay_sqlite: Some("3.51.0".into()),
                        store_sqlite: Some("3.51.0".into()),
                        store_session: StoreSession::Open,
                        build: other_build.clone(),
                    });
                    if channel
                        .send
                        .send(&Answer { id: call.id, reply }.encode().unwrap())
                        .is_err()
                    {
                        break;
                    }
                }
                Request::EndSession => {
                    server_endings.fetch_add(1, Ordering::SeqCst);
                    // Hold the connection open without answering until the test ends.
                    let _ = release_rx.recv_timeout(Duration::from_secs(30));
                    break;
                }
                _ => break,
            }
        }
    });
    let started = std::time::Instant::now();
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        let result = place(&fixture, false);
        let left = left(&fixture.folder);
        let overlay = fixture.run.join("overlay").join("1.sqlite").is_file();
        let _ = send.send((result, left, overlay));
    });
    let received = receive.recv_timeout(Duration::from_secs(5));
    let elapsed = started.elapsed();
    drop(release_tx);
    println!(
        "returned={} elapsed_ms={} hellos={} end_sessions={}",
        received.is_ok(),
        elapsed.as_millis(),
        hellos.load(Ordering::SeqCst),
        endings.load(Ordering::SeqCst)
    );
    let (result, left, overlay) = received.unwrap_or_else(|_| {
        panic!("placement did not return within 5 s on a kept another_build with slow EndSession")
    });
    assert!(
        elapsed < Duration::from_secs(5),
        "placement took too long: {elapsed:?}"
    );
    assert_eq!(hellos.load(Ordering::SeqCst), 1, "expected one Hello");
    assert_eq!(endings.load(Ordering::SeqCst), 1, "expected one EndSession");
    let refusal = result.expect_err("another build serving a Workspace must refuse Busy");
    assert_eq!(refusal.code, "Busy", "{refusal:?}");
    assert!(refusal.message.contains("host:w"), "{refusal:?}");
    assert!(
        refusal.message.contains("build aaaaaaaaaaaa"),
        "{refusal:?}"
    );
    assert_eq!(left, ["w"]);
    assert!(overlay);
}
