//! Acceptance checks for `workspace doctor` (`probe::workspace::probe`):
//! a daemon `sandbox.doctor_workspaces` row carrying `broken` (with no
//! `stopped` field) is reported as a `workspace.activity` error whose message
//! states that uncommitted changes are lost and names
//! `workspace unmount`, across activities.
// Probes the Unix Sandbox registry and its local daemon.
#![cfg(unix)]
use layerfs_home::disk::{paths, private_dir, write_entity, write_record};
use layerfs_home::record::process;
use layerfs_inspect::doctor::probe::{budget, workspace, Options, Probe};
use layerfs_inspect::doctor::verdict::{Status, Verdict};
use layerfs_inspect::node::kind::{Id, Kind};
use layerfs_inspect::node::Node;
use layerfs_protocol::daemon::{
    Answer, Call, DaemonBuild, DaemonPhase, DaemonStatus, Reply, Request, StoreSession,
};
use layerfs_protocol::duplex;
use layerfs_protocol::sdk::SdkValue;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const CLIENT_SECRET: [u8; 32] = [61; 32];
const SERVER_SECRET: [u8; 32] = [62; 32];
const INSTANCE: [u8; 32] = [63; 32];
const CAUSE: &str = "database disk image is malformed";

static NEXT: AtomicU64 = AtomicU64::new(0);

struct TempHome(PathBuf);
impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn t(text: &str) -> SdkValue {
    SdkValue::text(text)
}

fn ws_id(n: i64) -> String {
    format!("{n:064x}")
}

fn setup_home(ws_num: i64, ws_name: &str) -> TempHome {
    let dir = std::env::temp_dir().join(format!(
        "doctor-broken-ws-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    private_dir(&dir).unwrap();
    write_record(
        &dir.join("layerfs.json"),
        &SdkValue::map([
            ("layout", SdkValue::Int(3)),
            ("id", t("0123456789abcdef0123456789abcdef")),
        ]),
    )
    .unwrap();
    write_entity(
        &paths::store_record(&dir, "s"),
        &SdkValue::map([
            ("kind", t("sqlite")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
        ]),
    )
    .unwrap();
    write_entity(&paths::project_record(&dir, "s", "p"), &SdkValue::map([])).unwrap();
    let (start, boot) = process::me().unwrap();
    write_entity(
        &paths::sandbox_record(&dir, "sb"),
        &SdkValue::map([
            ("layout", SdkValue::Int(5)),
            ("id", t("sb")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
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
    let id = ws_id(ws_num);
    write_entity(
        &paths::workspace_dir(&dir, "sb").join(format!("{id}.json")),
        &SdkValue::map([
            ("id", t(&id)),
            ("name", t(ws_name)),
            ("project", t("p")),
            ("store", t("s")),
            ("branch", t("main")),
            ("path", t(&format!("/w/{ws_name}"))),
            ("namespace", SdkValue::Int(1)),
        ]),
    )
    .unwrap();
    TempHome(dir)
}

fn serve_doctor_rows(home: &Path, rows: Vec<SdkValue>) -> JoinHandle<()> {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let daemon_dir = paths::sandbox_dir(home, "sb").join("daemon").join("s");
    private_dir(daemon_dir.parent().unwrap()).unwrap();
    private_dir(&daemon_dir).unwrap();
    write_record(
        &daemon_dir.join("control.json"),
        &SdkValue::map([
            ("endpoint", t(&address)),
            ("secret", SdkValue::Bytes(CLIENT_SECRET.to_vec())),
            (
                "peer",
                SdkValue::Bytes(duplex::public_key(&SERVER_SECRET).unwrap().to_vec()),
            ),
            ("instance", SdkValue::Bytes(INSTANCE.to_vec())),
        ]),
    )
    .unwrap();

    std::thread::spawn(move || {
        let Ok((socket, _)) = listener.accept() else {
            return;
        };
        let timeout = Some(Duration::from_secs(5));
        let _ = socket.set_read_timeout(timeout);
        let _ = socket.set_write_timeout(timeout);
        let Ok(mut channel) = duplex::accept(
            socket,
            &SERVER_SECRET,
            duplex::public_key(&CLIENT_SECRET).unwrap(),
        ) else {
            return;
        };
        while let Ok(bytes) = channel.receive.receive() {
            let Ok(call) = Call::decode(bytes) else {
                break;
            };
            let reply = match call.request {
                Request::Hello(_) => Reply::Hello(DaemonStatus {
                    instance: INSTANCE,
                    phase: DaemonPhase::ControlReady,
                    overlay_sqlite: Some("3.51.0".into()),
                    store_sqlite: Some("3.51.0".into()),
                    store_session: StoreSession::Open,
                    build: DaemonBuild {
                        stamp: "unknown".into(),
                        sha256: [0; 32],
                    },
                }),
                Request::Sdk(sdk) if sdk.method == "sandbox.doctor_workspaces" => {
                    Reply::Sdk(SdkValue::map([
                        ("generation", t("0000000000000001")),
                        ("total", SdkValue::Int(rows.len() as i64)),
                        ("next_offset", SdkValue::Null),
                        ("workspaces", SdkValue::List(rows.clone())),
                    ]))
                }
                Request::EndSession => {
                    let _ = channel.send.send(
                        &Answer {
                            id: call.id,
                            reply: Reply::SessionEnded,
                        }
                        .encode()
                        .unwrap(),
                    );
                    break;
                }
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
    })
}

fn probe_workspace(home: &Path, name: &str) -> Verdict {
    let node = Node::new(Id::new(Kind::Workspace, format!("sb:{name}")));
    let options = Options::default();
    workspace::probe(&Probe {
        home,
        node: &node,
        options: &options,
        deadline: Instant::now() + budget(Kind::Workspace),
    })
}

#[test]
fn doctor_reports_broken_workspace_row_as_workspace_activity_with_discard_force_guidance() {
    for (num, activity, mounted) in [
        (1, "idle", true),
        (2, "uncertain", true),
        (3, "closing", false),
    ] {
        let home = setup_home(num, "agent");
        let row = SdkValue::map([
            ("workspace", t(&ws_id(num))),
            ("activity", t(activity)),
            ("mounted", SdkValue::Bool(mounted)),
            ("broken", t(CAUSE)),
        ]);
        let server = serve_doctor_rows(&home.0, vec![row]);
        let verdict = probe_workspace(&home.0, "agent");
        server.join().unwrap();

        assert_eq!(verdict.status, Status::Error, "{activity}: {verdict:?}");
        assert_eq!(
            verdict.check,
            Some("workspace.activity"),
            "{activity}: {verdict:?}"
        );
        let message = verdict.message.as_deref().unwrap_or("");
        assert!(
            message.contains(CAUSE),
            "{activity}: message missing cause: {message}"
        );
        assert!(
            message.contains("uncommitted changes are lost"),
            "{activity}: message must state uncommitted changes are lost: {message}"
        );
        assert!(
            message.contains("workspace unmount"),
            "{activity}: message must name: {message}"
        );
        assert_eq!(
            verdict.evidence.get_text("broken"),
            Some(CAUSE),
            "{activity}: {verdict:?}"
        );
        assert_eq!(
            verdict.evidence.get("stopped"),
            None,
            "{activity}: legacy stopped field must not be emitted: {verdict:?}"
        );
    }

    // Healthy row with broken: null reports ok.
    let home = setup_home(4, "healthy");
    let row = SdkValue::map([
        ("workspace", t(&ws_id(4))),
        ("activity", t("idle")),
        ("mounted", SdkValue::Bool(true)),
        ("broken", SdkValue::Null),
    ]);
    let server = serve_doctor_rows(&home.0, vec![row]);
    let verdict = probe_workspace(&home.0, "healthy");
    server.join().unwrap();
    assert_eq!(verdict, Verdict::ok());
}
