//! `sandbox.doctor` and `workspace.doctor` (layerfs-project#227 §3.2,
//! Ephemeral-AI-Lab/layerfs#829) through the call table against temporary
//! homes: a native Sandbox stand-in whose daemon answers and lists its
//! Workspaces, one of them failed, and one whose daemon is lost (its
//! Workspaces are `not_checked`, blocked by the daemon, and not tried).
//! These reach the walk (S1 pieces C and E): built `--no-run` until
//! integration.
use crate::nodes::{
    blocked_by, call, check_root, list, long, node, progressed, short, status, t, FULL,
};
use layerfs_api::home::{paths, process, write_entity, write_record};
use layerfs_protocol::daemon::{Answer, Call, DaemonPhase, DaemonStatus, Reply, Request};
use layerfs_protocol::duplex;
use layerfs_protocol::sdk::SdkValue;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

static NEXT: AtomicU64 = AtomicU64::new(0);

fn id(n: u8) -> String {
    format!("{n:064x}")
}

/// A home with Store `s` and project `s/p` on `native`, Sandbox `sb` on
/// `native` whose runtime is this test process, and Workspace records
/// `agent` (id 1) and `build` (id 2).
fn native_home() -> PathBuf {
    let home = std::env::temp_dir().join(format!(
        "layerfs-doctor-sandbox-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&home);
    crate::root::made(&home);
    short(&home, "home.init", &[]);
    short(&home, "store.create", &[("name", t("s"))]);
    write_entity(
        &paths::project_record(&home, "s", "p"),
        &SdkValue::map([("name", t("p"))]),
    )
    .unwrap();
    let (start, boot) = process::me().unwrap();
    write_entity(
        &paths::sandbox_record(&home, "sb"),
        &SdkValue::map([
            ("layout", SdkValue::Int(4)),
            ("name", t("sb")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("id", t("sb")),
            (
                "daemons",
                SdkValue::List(vec![SdkValue::map([
                    ("store", t("s")),
                    ("state", t("started")),
                ])]),
            ),
            (
                "environment",
                SdkValue::map([
                    ("runtime", t("process")),
                    ("pid", SdkValue::Int(std::process::id().into())),
                    ("start", t(&start.to_string())),
                    ("boot", t(&format!("{boot:032x}"))),
                ]),
            ),
        ]),
    )
    .unwrap();
    for (n, name) in [(1, "agent"), (2, "build")] {
        write_entity(
            &paths::workspace_dir(&home, "sb").join(format!("{}.json", id(n))),
            &SdkValue::map([
                ("id", t(&id(n))),
                ("name", t(name)),
                ("project", t("p")),
                ("store", t("s")),
                ("branch", t("main")),
                ("path", t(&format!("/w/{name}"))),
                ("namespace", SdkValue::Int(1)),
            ]),
        )
        .unwrap();
    }
    home
}

/// A stand-in daemon, serving until it is joined.
struct Server {
    stop: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
}

impl Server {
    /// Ends it once the session it serves is over; its panic, if it had one.
    fn join(self) -> std::thread::Result<()> {
        self.stop.store(true, Ordering::SeqCst);
        self.thread.join()
    }
}

/// Saves keys for a daemon at a fresh loopback port and serves the doctor's
/// sessions there (a Hello, then pages listing Workspace 1 idle and mounted
/// and Workspace 2 failed and mounted, then the end of each session).
fn daemon(home: &Path) -> Server {
    let listener = daemon_port(home);
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let thread = std::thread::spawn(move || {
        while !stopped.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((socket, _)) => session(socket),
                Err(_) => std::thread::sleep(Duration::from_millis(2)),
            }
        }
    });
    Server { stop, thread }
}

/// Saves keys for a daemon at a fresh loopback port: its listener, which
/// serves nothing (dropped, nothing listens there).
fn daemon_port(home: &Path) -> TcpListener {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let keys = SdkValue::map([
        ("endpoint", t(&listener.local_addr().unwrap().to_string())),
        ("secret", SdkValue::Bytes(vec![51; 32])),
        (
            "peer",
            SdkValue::Bytes(duplex::public_key(&[52; 32]).unwrap().to_vec()),
        ),
        ("instance", SdkValue::Bytes(vec![9; 32])),
    ]);
    // records layout 4: the keys of its daemon of Store `s`
    let folder = paths::sandbox_dir(home, "sb").join("daemon").join("s");
    layerfs_home::disk::private_dir(folder.parent().unwrap()).unwrap();
    layerfs_home::disk::private_dir(&folder).unwrap();
    write_record(&folder.join("control.json"), &keys).unwrap();
    listener
}

/// One doctor session with the stand-in daemon.
fn session(socket: std::net::TcpStream) {
    socket.set_nonblocking(false).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let peer = duplex::public_key(&[51; 32]).unwrap();
    let Ok(mut channel) = duplex::accept(socket, &[52; 32], peer) else {
        return;
    };
    while let Ok(bytes) = channel.receive.receive() {
        let call = Call::decode(bytes).unwrap();
        let reply = match &call.request {
            Request::Hello(_) => Reply::Hello(DaemonStatus {
                instance: [9; 32],
                phase: DaemonPhase::ControlReady,
                overlay_sqlite: Some("fixture-sqlite".into()),
                store_sqlite: Some("fixture-sqlite".into()),
                store_session: layerfs_protocol::daemon::StoreSession::Open,
                build: layerfs_protocol::daemon::DaemonBuild {
                    stamp: "unknown".to_owned(),
                    sha256: [0; 32],
                },
            }),
            Request::Sdk(sdk) => {
                assert_eq!(sdk.method, "sandbox.doctor_workspaces");
                let row = |n: u8, activity: &str| {
                    SdkValue::map([
                        ("workspace", t(&id(n))),
                        ("activity", t(activity)),
                        ("mounted", SdkValue::Bool(true)),
                    ])
                };
                Reply::Sdk(SdkValue::map([
                    ("generation", t("0000000000000001")),
                    ("total", SdkValue::Int(3)),
                    ("next_offset", SdkValue::Null),
                    (
                        "workspaces",
                        SdkValue::List(vec![row(1, "idle"), row(2, "failed"), row(3, "idle")]),
                    ),
                ]))
            }
            Request::EndSession => Reply::SessionEnded,
            other => panic!("the doctor sends only reads: {other:?}"),
        };
        let end = matches!(reply, Reply::SessionEnded);
        let answer = Answer { id: call.id, reply }.encode().unwrap();
        if channel.send.send(&answer).is_err() || end {
            // the caller closes its side after the end: wait for it
            let _ = channel.receive.receive();
            return;
        }
    }
}

#[test]
#[cfg_attr(not(feature = "machine"), ignore = "needs the machine feature")]
fn a_native_sandbox_s_failed_workspace_is_its_activity_error() {
    let home = native_home();
    let server = daemon(&home);
    let sb = [("sandbox", t("sb"))];
    let (answer, events) = call(&home, "sandbox.doctor", &[sb[0].clone(), FULL]);
    let answer = answer.unwrap();
    // the short form: the path to the one node that is not ok
    let build = node(&answer, "workspace:sb:build");
    assert_eq!(status(build), "error", "{answer:?}");
    assert_eq!(build.get_text("check"), Some("workspace.activity"));
    // no call gives up an uncertain outcome's custody: no fix (D6)
    assert!(build.get("fix").is_none(), "{build:?}");
    assert!(
        crate::nodes::find(&answer, "workspace:sb:agent").is_none(),
        "an ok node is not in the short form: {answer:?}"
    );
    // one event per finished node: the Sandbox, its daemon, its Workspaces
    let finished = progressed(&events);
    assert_eq!(finished.len(), 5, "{events:?}");
    let report = long(&home, "sandbox.doctor", &[sb[0].clone(), FULL]);
    server.join().unwrap();
    check_root("sandbox.doctor", &report, "sandbox:sb");
    assert_eq!(status(&report), "ok");
    assert_eq!(
        report.get("rollup").and_then(|r| r.get_text("status")),
        Some("error"),
        "{report:?}"
    );
    assert_eq!(status(node(&report, "daemon:sb/s")), "ok", "{report:?}");
    assert_eq!(status(node(&report, "workspace:sb:agent")), "ok");
    let unrecorded_id = format!("workspace:sb:{}", id(3));
    let unrecorded = node(&report, &unrecorded_id);
    assert_eq!(unrecorded.get_text("check"), Some("workspace.listed"));
    assert_eq!(
        unrecorded
            .get("evidence")
            .and_then(|facts| facts.get("recorded")),
        Some(&SdkValue::Bool(false))
    );
    let build = node(&report, "workspace:sb:build");
    assert_eq!(build.get("remedy"), Some(&SdkValue::Null));
    assert!(build.get_text("no_fix_reason").is_some(), "{build:?}");
    // without --full: the Sandbox and its daemon, no Workspace
    let server = daemon(&home);
    let report = long(&home, "sandbox.doctor", &sb);
    assert!(
        list(node(&report, "daemon:sb/s"), "workspaces").is_empty(),
        "{report:?}"
    );
    // the Workspace's own doctor gives the same node (#829)
    let report = long(&home, "workspace.doctor", &[("workspace", t("sb:build"))]);
    server.join().unwrap();
    check_root("workspace.doctor", &report, "workspace:sb:build");
    assert_eq!(status(&report), "error");
    assert_eq!(report.get_text("check"), Some("workspace.activity"));
    let _ = std::fs::remove_dir_all(home);
}

#[test]
#[cfg_attr(not(feature = "machine"), ignore = "needs the machine feature")]
fn a_lost_daemon_leaves_its_workspaces_blocked_by_it() {
    let home = native_home();
    drop(daemon_port(&home));
    let report = long(&home, "sandbox.doctor", &[("sandbox", t("sb")), FULL]);
    let daemon = node(&report, "daemon:sb/s");
    assert_eq!(status(daemon), "error", "{report:?}");
    assert_eq!(daemon.get_text("check"), Some("daemon.answer"));
    for workspace in ["workspace:sb:agent", "workspace:sb:build"] {
        let found = node(&report, workspace);
        assert_eq!(status(found), "not_checked", "{found:?}");
        assert_eq!(
            blocked_by(found),
            Some(("daemon".to_owned(), "sb/s".to_owned(), "error".to_owned()))
        );
    }
    let answer = short(&home, "workspace.doctor", &[("workspace", t("sb:agent"))]);
    assert_eq!(status(&answer), "not_checked", "{answer:?}");
    assert!(blocked_by(&answer).is_some(), "{answer:?}");
    // a Workspace that is not there is refused
    let missing = call(&home, "workspace.doctor", &[("workspace", t("sb:none"))]).0;
    assert!(missing.unwrap_err().starts_with("NotFound: "));
    let _ = std::fs::remove_dir_all(home);
}
