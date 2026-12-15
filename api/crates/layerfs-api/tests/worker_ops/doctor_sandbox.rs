//! `doctor.sandbox` through a real worker (layerfs-project#227 §2.2): the
//! caller's one request with a deadline (`probe::remote`), the worker's
//! fixed root, real authenticated daemon channels, no lease and no record
//! changed; the answer is node verdicts of the Sandbox, its daemon and its
//! Workspaces (those the worker's records name and those its daemon lists
//! that no record names). A list with no verdict leaves its Workspaces
//! `not_checked`, a daemon that does not answer blocks them.
//!
//! A Workspace that is a doctor's root is asked of the worker alone, by one
//! request scoped to it.
//!
//! The worker serves `doctor.sandbox` with `probe::remote::in_worker` once
//! the S1 integration switches `worker/ops.rs` to it.
use layerfs_home::disk::{paths, private_dir, write_entity, write_record};
use layerfs_home::record::process;
use layerfs_inspect::doctor::probe::{budget, remote, workspace, Options, Probe};
use layerfs_inspect::doctor::verdict::{Reason, Status, Verdict};
use layerfs_inspect::node::kind::{Id, Kind};
use layerfs_inspect::node::Node;
use layerfs_protocol::{
    daemon::{Answer, Call, DaemonPhase, DaemonStatus, Reply, Request, StoreSession},
    duplex,
    sdk::{SdkRefusal, SdkValue},
};
use std::collections::BTreeMap;
use std::net::TcpListener;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static NEXT: AtomicU64 = AtomicU64::new(0);
fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}
fn home() -> PathBuf {
    let home = std::env::temp_dir().join(format!(
        "doctor-sandbox-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    private_dir(&home).unwrap();
    write_record(
        &home.join("layerfs.json"),
        &SdkValue::map([
            ("layout", SdkValue::Int(3)),
            ("id", t("0123456789abcdef0123456789abcdef")),
        ]),
    )
    .unwrap();
    home
}
/// Store `s` and machine `vm1`, a Lima VM whose calls run in its worker,
/// with Sandbox `sb` on it.
fn on_vm1(home: &Path) {
    write_entity(
        &paths::store_record(home, "s"),
        &SdkValue::map([("kind", t("sqlite")), ("machine", t("vm1"))]),
    )
    .unwrap();
    write_entity(
        &paths::machine_record(home, "vm1"),
        &SdkValue::map([
            ("platform", t("lima")),
            ("vm_name", t("layerfs-test-vm1")),
            ("state", t("running")),
        ]),
    )
    .unwrap();
    sandbox(home, "vm1", SdkValue::Null);
}
fn tree(home: &Path) -> BTreeMap<PathBuf, (u64, i64, i64, u32)> {
    let mut found = BTreeMap::new();
    let mut pending = vec![home.to_owned()];
    while let Some(path) = pending.pop() {
        let meta = std::fs::symlink_metadata(&path).unwrap();
        found.insert(
            path.clone(),
            (meta.len(), meta.mtime(), meta.mtime_nsec(), meta.mode()),
        );
        if meta.is_dir() {
            for e in std::fs::read_dir(path).unwrap() {
                pending.push(e.unwrap().path());
            }
        }
    }
    found
}
/// Workspace record `name` of Sandbox `sb`, of Store `s`, with id `id`.
fn recorded(home: &Path, id: &str, name: &str) {
    write_entity(
        &paths::workspace_dir(home, "sb").join(format!("{id}.json")),
        &SdkValue::map([
            ("id", t(id)),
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
/// The 64-hex id of the `n`th listed Workspace.
fn id(n: i64) -> String {
    format!("{n:064x}")
}
fn sandbox(home: &Path, machine: &str, environment: SdkValue) {
    write_entity(
        &paths::sandbox_record(home, "sb"),
        &SdkValue::map([
            ("layout", SdkValue::Int(4)),
            ("machine", t(machine)),
            ("id", t("sb")),
            ("environment", environment),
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
}
/// Where Sandbox `sb`'s daemon of Store `s` keeps its keys, the folders
/// made.
fn keys_file(home: &Path) -> PathBuf {
    let folder = paths::sandbox_dir(home, "sb").join("daemon").join("s");
    private_dir(folder.parent().unwrap()).unwrap();
    private_dir(&folder).unwrap();
    folder.join("control.json")
}
fn local_record() -> SdkValue {
    let (start, boot) = process::me().unwrap();
    SdkValue::map([
        ("runtime", t("process")),
        ("pid", SdkValue::Int(std::process::id().into())),
        ("start", t(&start.to_string())),
        ("boot", t(&format!("{boot:032x}"))),
    ])
}
#[derive(Clone, Copy)]
enum Mode {
    /// 33 idle, mounted Workspaces over two pages.
    Pages,
    /// The registry is held.
    Busy,
}
/// A daemon for the keys under `home`, serving one session.
fn daemon(home: &Path, mode: Mode) -> (String, std::thread::JoinHandle<usize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let keys = SdkValue::map([
        ("endpoint", t(&address)),
        ("secret", SdkValue::Bytes(vec![51; 32])),
        (
            "peer",
            SdkValue::Bytes(duplex::public_key(&[52; 32]).unwrap().to_vec()),
        ),
        ("instance", SdkValue::Bytes(vec![9; 32])),
    ]);
    write_record(&keys_file(home), &keys).unwrap();
    let handle = std::thread::spawn(move || {
        let until = Instant::now() + Duration::from_secs(5);
        let socket = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(2))
                }
                Err(_) => return 0,
            }
        };
        socket.set_nonblocking(false).unwrap();
        let timeout = Some(Duration::from_secs(2));
        socket.set_read_timeout(timeout).unwrap();
        socket.set_write_timeout(timeout).unwrap();
        let Ok(mut channel) =
            duplex::accept(socket, &[52; 32], duplex::public_key(&[51; 32]).unwrap())
        else {
            return 0;
        };
        let call = Call::decode(channel.receive.receive().unwrap()).unwrap();
        assert!(matches!(call.request, Request::Hello(_)));
        let reply = Reply::Hello(DaemonStatus {
            instance: [9; 32],
            phase: DaemonPhase::ControlReady,
            overlay_sqlite: Some("fixture-sqlite".into()),
            store_sqlite: Some("fixture-sqlite".into()),
            store_session: StoreSession::Unknown,
            build: layerfs_protocol::daemon::DaemonBuild {
                stamp: "unknown".to_owned(),
                sha256: [0; 32],
            },
        });
        let sent = Answer { id: call.id, reply }.encode().unwrap();
        channel.send.send(&sent).unwrap();
        let mut calls = 0;
        while let Ok(bytes) = channel.receive.receive() {
            let call = Call::decode(bytes).unwrap();
            if matches!(call.request, Request::EndSession) {
                let reply = Reply::SessionEnded;
                let _ = channel
                    .send
                    .send(&Answer { id: call.id, reply }.encode().unwrap());
                let _ = channel.receive.receive();
                break;
            }
            let Request::Sdk(sdk) = &call.request else {
                panic!("only the read-only list is asked")
            };
            assert_eq!(sdk.method, "sandbox.doctor_workspaces");
            calls += 1;
            let offset = sdk.args.get_int("offset").unwrap();
            let reply = match mode {
                Mode::Busy => Reply::SdkRefused(SdkRefusal {
                    code: "Busy".into(),
                    message: "not echoed".into(),
                    detail: SdkValue::Null,
                }),
                Mode::Pages => {
                    let count = if offset == 0 { 32 } else { 1 };
                    let rows = (offset..offset + count)
                        .map(|n| {
                            SdkValue::map([
                                ("workspace", t(&id(n + 1))),
                                ("activity", t("idle")),
                                ("mounted", SdkValue::Bool(true)),
                            ])
                        })
                        .collect();
                    let next = match offset {
                        0 => SdkValue::Int(32),
                        _ => SdkValue::Null,
                    };
                    Reply::Sdk(SdkValue::map([
                        ("generation", t("0000000000000001")),
                        ("total", SdkValue::Int(33)),
                        ("next_offset", next),
                        ("workspaces", SdkValue::List(rows)),
                    ]))
                }
            };
            if channel
                .send
                .send(&Answer { id: call.id, reply }.encode().unwrap())
                .is_err()
            {
                break;
            }
        }
        calls
    });
    (address, handle)
}

#[test]
#[ignore = "bounded worker child, launched and killed by the tests below"]
fn worker_fixture_server() {
    let root = PathBuf::from(std::env::var_os("LFS_DOCTOR_TEST_ROOT").unwrap());
    let listener = TcpListener::bind(std::env::var("LFS_DOCTOR_TEST_ADDRESS").unwrap()).unwrap();
    layerfs_home::disk::guest::serve_root(&root);
    std::fs::write(root.join("ready"), b"ready").unwrap();
    layerfs_api::worker::serve::serve(listener, "worker-secret".into(), root).unwrap();
}
struct ChildGuard(std::process::Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
/// A real worker for machine `vm1` of `home`, serving its root `guest`,
/// once its startup writes are in.
fn worker(home: &Path, guest: &Path) -> ChildGuard {
    let reservation = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = reservation.local_addr().unwrap().to_string();
    drop(reservation);
    write_record(
        &paths::worker_record(home, "vm1"),
        &SdkValue::map([("address", t(&address)), ("secret", t("worker-secret"))]),
    )
    .unwrap();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "doctor_sandbox::worker_fixture_server",
            "--ignored",
        ])
        .env("LFS_DOCTOR_TEST_ROOT", guest)
        .env("LFS_DOCTOR_TEST_ADDRESS", address)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut child = ChildGuard(child);
    let until = Instant::now() + Duration::from_secs(5);
    while !guest.join("ready").exists() {
        assert!(child.0.try_wait().unwrap().is_none(), "worker child exited");
        assert!(Instant::now() < until, "worker child readiness deadline");
        std::thread::sleep(Duration::from_millis(5));
    }
    // `ready` is written before `serve`, which still records the worker's
    // incarnation and sweeps its root before the first request
    let mut before = tree(guest);
    loop {
        std::thread::sleep(Duration::from_millis(50));
        let now = tree(guest);
        if now == before && guest.join("worker-incarnation.json").exists() {
            break;
        }
        before = now;
        assert!(
            Instant::now() < until,
            "worker child startup writes deadline"
        );
    }
    child
}
/// `doctor.sandbox` of Sandbox `sb` in `home`, as the walk asks it.
fn ask(home: &Path) -> Vec<(Node, Verdict)> {
    let node = Node::new(Id::new(Kind::Sandbox, "sb"));
    let options = Options::default();
    let asked = remote::remote(&Probe {
        home,
        node: &node,
        options: &options,
        deadline: Instant::now() + Duration::from_secs(2),
    });
    asked
        .expect("asked of the worker")
        .unwrap_or_else(|reason| panic!("no answer: {reason:?}"))
}

#[test]
fn the_worker_answers_node_verdicts_from_its_fixed_root_without_lease_or_record_changes() {
    let home = home();
    let guest = home.join("guest-data");
    private_dir(&guest).unwrap();
    // the worker first: its start closes every Sandbox record already in
    // its root (a previous incarnation's, one root, one build, 2026-12-09)
    let child = worker(&home, &guest);
    sandbox(&guest, layerfs_home::names::HOST_MACHINE, local_record());
    recorded(&guest, &id(1), "agent");
    let (_, daemon) = daemon(&guest, Mode::Pages);
    on_vm1(&home);
    let before = (tree(&home), tree(&guest));
    let nodes = ask(&home);
    assert_eq!(before, (tree(&home), tree(&guest)));
    assert_eq!(daemon.join().unwrap(), 2);
    // the Sandbox, its daemon, its recorded Workspace and the 32 more its
    // daemon lists, named by the worker's own records
    assert_eq!(nodes.len(), 35, "{nodes:?}");
    assert_eq!(nodes[0].0.id, Id::new(Kind::Sandbox, "sb"));
    assert_eq!(nodes[0].1, Verdict::ok());
    assert_eq!(nodes[1].0.id, Id::new(Kind::Daemon, "sb/s"));
    assert_eq!(nodes[1].1, Verdict::ok());
    let agent = Id::new(Kind::Workspace, "sb:agent");
    let (_, verdict) = (nodes.iter().find(|(node, _)| node.id == agent)).unwrap();
    assert_eq!(verdict, &Verdict::ok());
    assert!(!nodes
        .iter()
        .any(|(node, _)| node.id == Id::new(Kind::Workspace, format!("sb:{}", id(1)))));
    let strays = (nodes.iter())
        .filter(|(_, verdict)| verdict.check == Some("workspace.listed"))
        .count();
    assert_eq!(strays, 32);
    assert!(!paths::lease_dir(&guest, "s").exists());
    drop(child);
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_busy_list_in_the_worker_leaves_its_workspaces_not_checked_never_ok() {
    let home = home();
    let guest = home.join("guest-data");
    private_dir(&guest).unwrap();
    // the worker first: its start closes every Sandbox record already in
    // its root (a previous incarnation's, one root, one build, 2026-12-09)
    let child = worker(&home, &guest);
    sandbox(&guest, layerfs_home::names::HOST_MACHINE, local_record());
    recorded(&guest, &id(1), "agent");
    let (_, daemon) = daemon(&guest, Mode::Busy);
    on_vm1(&home);
    let nodes = ask(&home);
    assert_eq!(daemon.join().unwrap(), 1);
    assert_eq!(nodes.len(), 3, "{nodes:?}");
    assert_eq!(nodes[2].0.id, Id::new(Kind::Workspace, "sb:agent"));
    assert_eq!(nodes[2].1.status, Status::NotChecked);
    assert_eq!(nodes[2].1.reason, Some(Reason::Busy));
    drop(child);
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_daemon_that_does_not_answer_in_the_worker_blocks_its_workspaces() {
    let home = home();
    let guest = home.join("guest-data");
    private_dir(&guest).unwrap();
    // the worker first: its start closes every Sandbox record already in
    // its root (a previous incarnation's, one root, one build, 2026-12-09)
    let child = worker(&home, &guest);
    sandbox(&guest, layerfs_home::names::HOST_MACHINE, local_record());
    recorded(&guest, &id(1), "agent");
    // a saved endpoint nothing listens on any more
    let (address, server) = daemon(&guest, Mode::Pages);
    let _ = std::net::TcpStream::connect(&address);
    server.join().unwrap();
    on_vm1(&home);
    let nodes = ask(&home);
    assert_eq!(nodes.len(), 3, "{nodes:?}");
    assert_eq!(nodes[1].1.check, Some("daemon.answer"));
    let by = nodes[2].1.blocked_by.as_ref().unwrap();
    assert_eq!(by.by, Id::new(Kind::Daemon, "sb/s"));
    assert_eq!(by.status, Status::Error);
    drop(child);
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_workspace_doctor_on_a_worker_machine_asks_the_worker_for_that_workspace_alone() {
    let home = home();
    let guest = home.join("guest-data");
    private_dir(&guest).unwrap();
    // the worker first: its start closes every Sandbox record already in
    // its root (a previous incarnation's, one root, one build, 2026-12-09)
    let child = worker(&home, &guest);
    sandbox(&guest, layerfs_home::names::HOST_MACHINE, local_record());
    recorded(&guest, &id(33), "last");
    let (_, daemon) = daemon(&guest, Mode::Pages);
    on_vm1(&home);
    let node = Node::new(Id::new(Kind::Workspace, "sb:last"));
    let options = Options::default();
    let verdict = workspace::probe(&Probe {
        home: &home,
        node: &node,
        options: &options,
        deadline: Instant::now() + budget(Kind::Workspace),
    });
    assert_eq!(verdict, Verdict::ok());
    // its daemon's whole list, both pages, read inside the worker
    assert_eq!(daemon.join().unwrap(), 2);
    drop(child);
    std::fs::remove_dir_all(home).unwrap();
}
