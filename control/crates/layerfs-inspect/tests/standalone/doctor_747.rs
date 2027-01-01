//! The Ephemeral-AI-Lab/layerfs#747 reproduction gives `workspace.activity`
//! with `no_fix_reason`; privileged Linux container (a real FUSE mount, and
//! root to mount fusectl): it runs in the mount lane (`tools/ci_tests.py`
//! `INSPECT_MOUNT_TARGETS`), not the fast tier.
//!
//! A real daemon `Service` over an installed Store mounts a Workspace in
//! the kernel; a file is written through the mount; its Commit meets an
//! outcome the daemon cannot settle (the overlay's own `Uncertain`, after a
//! `Quarantined` session), so the daemon keeps the capture's custody:
//! the Workspace stays uncertain until explicit destructive unmount.
//! The daemon's real registry is served to the probes on a loopback Noise
//! channel (its Hello answered by the test: the session is the subject of
//! `doctor_store_session.rs` uses a real daemon Hello), and the probes read it as they read any
//! daemon: the Workspace probe and the worker's side of `doctor.sandbox`
//! both answer `workspace.activity`, an error with `no_fix_reason` and no
//! remedy, and the Sandbox's rollup is not `ok`.
#![cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "../../../../../engine/crates/layerfs-daemon/tests/support/mounted.rs"]
mod mounted;
#[allow(dead_code)]
#[path = "../../../../../engine/crates/layerfs-daemon/tests/support/install/host.rs"]
mod support;

use layerfs_daemon::bootstrap::open_store_observed;
use layerfs_daemon::store::CommitError;
use layerfs_history::{BranchId, WorkspaceId};
use layerfs_home::disk::{paths, private_dir, write_entity, write_record};
use layerfs_inspect::doctor::probe::{budget, remote, workspace, Options, Probe};
use layerfs_inspect::doctor::verdict::{Rollup, Status, Verdict};
use layerfs_inspect::node::kind::{Id, Kind};
use layerfs_inspect::node::Node;
use layerfs_overlay::OverlayError;
use layerfs_persistence::{PersistenceConfig, SqlitePersistenceProfile};
use layerfs_protocol::daemon::{
    Activity, Answer, Call, CommitControl, DaemonPhase, DaemonStatus, Reply, Request, StoreSession,
};
use layerfs_protocol::duplex;
use layerfs_protocol::sdk::SdkValue;
use layerfs_storage::ReservationBlocks;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const TAG: u8 = 74;

fn t(text: &str) -> SdkValue {
    SdkValue::text(text)
}

/// Serves `sessions` control sessions of `service`'s registry on a loopback
/// port: Hello answered ready, every SDK call by the daemon itself.
fn serve(
    service: Arc<layerfs_daemon::workspace::Service>,
    sessions: usize,
) -> (String, std::thread::JoinHandle<usize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let handle = std::thread::spawn(move || {
        let mut calls = 0;
        for _ in 0..sessions {
            let until = Instant::now() + Duration::from_secs(10);
            let socket = loop {
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < until =>
                    {
                        std::thread::sleep(Duration::from_millis(2))
                    }
                    Err(_) => return calls,
                }
            };
            socket.set_nonblocking(false).unwrap();
            let timeout = Some(Duration::from_secs(5));
            socket.set_read_timeout(timeout).unwrap();
            socket.set_write_timeout(timeout).unwrap();
            let Ok(mut channel) =
                duplex::accept(socket, &[52; 32], duplex::public_key(&[51; 32]).unwrap())
            else {
                continue;
            };
            while let Ok(bytes) = channel.receive.receive() {
                let call = Call::decode(bytes).unwrap();
                let reply = match &call.request {
                    Request::Hello(_) => Reply::Hello(DaemonStatus {
                        instance: [9; 32],
                        phase: DaemonPhase::ControlReady,
                        store_session: StoreSession::Quarantined,
                        build: layerfs_protocol::daemon::DaemonBuild {
                            stamp: "unknown".to_owned(),
                            sha256: [0; 32],
                        },
                    }),
                    Request::EndSession => Reply::SessionEnded,
                    Request::Sdk(_) => {
                        calls += 1;
                        match service.execute_control(&call.request) {
                            Ok(success) => success.reply,
                            Err(_) => break,
                        }
                    }
                    other => panic!("the doctor sent {other:?}"),
                };
                let end = matches!(reply, Reply::SessionEnded);
                let sent = Answer { id: call.id, reply }.encode().unwrap();
                if channel.send.send(&sent).is_err() || end {
                    let _ = channel.receive.receive();
                    break;
                }
            }
        }
        calls
    });
    (address, handle)
}

/// A home whose Sandbox `sb` (on the host machine, its runtime this
/// process) has a daemon of Store `s` at `endpoint` and records Workspace
/// `work` with id `id`.
fn home(endpoint: &str, id: &str) -> PathBuf {
    let home = std::env::temp_dir().join(format!("doctor-747-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    private_dir(&home).unwrap();
    write_record(
        &home.join("layerfs.json"),
        &SdkValue::map([
            ("layout", SdkValue::Int(3)),
            ("id", t("0123456789abcdef0123456789abcdef")),
        ]),
    )
    .unwrap();
    let host = layerfs_home::names::HOST_MACHINE;
    write_entity(
        &paths::store_record(&home, "s"),
        &SdkValue::map([("kind", t("sqlite")), ("machine", t(host))]),
    )
    .unwrap();
    let (start, boot) = layerfs_home::record::process::me().unwrap();
    write_entity(
        &paths::sandbox_record(&home, "sb"),
        &SdkValue::map([
            ("layout", SdkValue::Int(5)),
            ("machine", t(host)),
            ("id", t("sb")),
            (
                "environment",
                SdkValue::map([
                    ("runtime", t("process")),
                    ("pid", SdkValue::Int(std::process::id().into())),
                    ("start", t(&start.to_string())),
                    ("boot", t(&format!("{boot:032x}"))),
                ]),
            ),
            (
                "daemons",
                SdkValue::List(vec![SdkValue::map([
                    ("store", t("s")),
                    ("state", t("started")),
                ])]),
            ),
        ]),
    )
    .unwrap();
    write_entity(
        &paths::workspace_dir(&home, "sb").join(format!("{id}.json")),
        &SdkValue::map([
            ("id", t(id)),
            ("name", t("work")),
            ("project", t("p")),
            ("store", t("s")),
            ("branch", t("main")),
            ("path", t("/w/work")),
            ("namespace", SdkValue::Int(1)),
        ]),
    )
    .unwrap();
    let folder = paths::sandbox_dir(&home, "sb").join("daemon").join("s");
    private_dir(folder.parent().unwrap()).unwrap();
    private_dir(&folder).unwrap();
    write_record(
        &folder.join("control.json"),
        &SdkValue::map([
            ("endpoint", t(endpoint)),
            ("secret", SdkValue::Bytes(vec![51; 32])),
            (
                "peer",
                SdkValue::Bytes(duplex::public_key(&[52; 32]).unwrap().to_vec()),
            ),
            ("instance", SdkValue::Bytes(vec![9; 32])),
        ]),
    )
    .unwrap();
    home
}

fn activity(verdict: &Verdict) {
    assert_eq!(verdict.status, Status::Error, "{verdict:?}");
    assert_eq!(verdict.check, Some("workspace.activity"), "{verdict:?}");
    assert!(verdict.remedy.is_none(), "{verdict:?}");
    let why = verdict.no_fix_reason.as_deref().unwrap_or_default();
    assert!(
        why.contains("unmount loses uncommitted changes"),
        "{verdict:?}"
    );
    assert!(why.contains("layerfs workspace unmount"), "{verdict:?}");
    assert!(verdict
        .evidence
        .get_text("broken")
        .unwrap()
        .contains("Check history"));
    assert_eq!(verdict.evidence.get_text("activity"), Some("uncertain"));
}

#[test]
fn an_uncertain_commit_outcome_is_workspace_activity_with_no_fix_reason() {
    support::shared_control();
    let kernel = support::Fixture::new("doctor-747", None);
    let target = PathBuf::from(&kernel.project.manifest.locator);
    std::fs::copy(&kernel.project.store.path, &target).unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
    let opened = open_store_observed(
        PersistenceConfig::sqlite(&target).with_sqlite_profile(SqlitePersistenceProfile::Normal),
        &kernel.project.manifest.binding,
        kernel.project.manifest.cursor_key,
        16,
        64 * 1024 * 1024,
        ReservationBlocks::default(),
    )
    .unwrap();
    let branch = BranchId::from_bytes(kernel.project.manifest.branch).unwrap();
    let harness = mounted::Harness::new(opened.store.clone(), &kernel.directory, branch);
    let ready = harness.mount(TAG);
    let token = ready.token;
    // a change through the kernel mount, so the Commit has a capture
    std::fs::write(Path::new(&ready.directory).join("747.txt"), b"after\n").unwrap();
    // its Commit's outcome is not known: the daemon keeps custody
    let uncertain = harness.service.execute(
        &Request::Commit(
            CommitControl {
                caller: None,
                token,
                force: false,
                message: None,
                expected: None,
            },
            None,
        ),
        |_, _, _| {
            Err(CommitError::Workspace(
                OverlayError::Uncertain {
                    cause: Box::new(OverlayError::Broken),
                    completion: None,
                }
                .into(),
            ))
        },
    );
    assert!(uncertain.is_err(), "the Commit was settled");
    drop(uncertain);
    assert_eq!(harness.status(token).activity, Activity::Uncertain);
    let id = layerfs_store_service::lookup::hex(
        &WorkspaceId::from_authority([TAG; 32]).unwrap().to_bytes(),
    );
    // two sessions: the Workspace probe's, and the worker side's (where the
    // daemon's probe and its one list share one)
    let (endpoint, server) = serve(harness.service.clone(), 2);
    let home = home(&endpoint, &id);
    let node = Node::new(Id::new(Kind::Workspace, "sb:work"));
    let options = Options::default();
    let verdict = workspace::probe(&Probe {
        home: &home,
        node: &node,
        options: &options,
        deadline: Instant::now() + budget(Kind::Workspace),
    });
    activity(&verdict);
    // The worker reads the Workspace registry even while the daemon's
    // Store session is quarantined.
    let nodes = remote::subtree(&home, "sb", Instant::now() + remote::WINDOW);
    let ids: Vec<String> = nodes.iter().map(|(node, _)| node.id.to_string()).collect();
    assert_eq!(ids, ["sandbox:sb", "daemon:sb/s", "workspace:sb:work"]);
    assert_eq!(nodes[0].1, Verdict::ok());
    let daemon = &nodes[1].1;
    assert_eq!(daemon.status, Status::Error);
    assert_eq!(daemon.check, Some("daemon.store_session"));
    assert!(daemon.no_fix_reason.is_some());
    activity(&nodes[2].1);
    let mut rollup = Rollup::default();
    for (_, verdict) in &nodes {
        rollup.add(verdict.status);
    }
    assert_eq!(rollup.status(), Status::Error);
    assert_eq!(server.join().unwrap(), 2);
    println!("DOCTOR_747 activity=uncertain check=workspace.activity no_fix_reason=true remedy=none rollup=error");

    let done = harness.try_unmount(token).unwrap();
    assert!(matches!(done.reply, Reply::ForceUnmounted(closed)
        if closed.token == token && closed.commit == layerfs_protocol::daemon::CommitKnowledge::Unknown));
    harness.stop_retained();
    drop(opened);
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&kernel.directory);
}
