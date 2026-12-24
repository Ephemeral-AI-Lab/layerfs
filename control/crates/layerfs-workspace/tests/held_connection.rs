//! A mount into a Sandbox whose daemon this process has reached makes no
//! connection of its own: whether the daemon answers is asked on one this
//! process holds to it, which then carries the mount.
//!
//! Nothing runs: a stand-in daemon answers Hello, binds and attaches.
use layerfs_content::ObjectId;
use layerfs_history::{BranchId, BranchRecord, BranchSnapshot, HistoryName, LayerId, LayerStackId};
use layerfs_home::disk::{paths, write_record};
use layerfs_home::secret::keys;
use layerfs_protocol::daemon::{
    Answer, Call as ControlCall, DaemonBuild, DaemonPhase, DaemonStatus, MountReceipt, ReadyMount,
    Reply, Request, WorkspaceToken,
};
use layerfs_protocol::duplex;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::lifecycle::registry::{SandboxState, ENVIRONMENTS, SANDBOXES};
use layerfs_sandbox::record::{discovery, DaemonRecord, Local};
use layerfs_sandbox::route::daemon::channel::pool::{Controls, Dial};
use layerfs_sandbox::route::machine::{Call, Host, Message};
use layerfs_sandbox::{ContainerId, LocalRecord, ProcessProvider, SandboxRecord};
use layerfs_workspace::route::dispatch;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

const CLIENT_PRIVATE: [u8; 32] = [2; 32];
const DAEMON_PRIVATE: [u8; 32] = [1; 32];
const DAEMON_INSTANCE: [u8; 32] = [3; 32];
/// How long the stand-in waits for a call.
const SOON: Duration = Duration::from_secs(20);

fn bound(branch: &str) -> BranchSnapshot {
    let root = ObjectId::for_bytes(b"a mount's root");
    BranchSnapshot {
        branch: BranchRecord {
            forked_from: None,
            id: BranchId::from_authority([1; 16]),
            stack: LayerStackId::from_authority([2; 16]),
            name: HistoryName::new(branch).unwrap(),
            base_layer: LayerId::from_bytes([0x32; 33]).unwrap(),
            head_commit: None,
        },
        head_root: Some(root),
        base_root: root,
        effective_root: root,
        scope: ObjectId::for_bytes(b"scope"),
        profile: layerfs_content::filesystem::profile_id(),
    }
}

fn ready(token: WorkspaceToken) -> ReadyMount {
    ReadyMount {
        token,
        directory: format!("/workspaces/{}", token.namespace),
        receipt: MountReceipt {
            mount: 1,
            root: 1,
            mount_id: 1,
            device_major: 0,
            device_minor: 1,
            abi_major: 7,
            abi_minor: 31,
            offered: u64::MAX,
            selected: 0,
            max_write: 1 << 20,
            max_readahead: 1 << 20,
            max_background: 1,
            congestion_threshold: 1,
            page_size: 4096,
            loops: 1,
            abort_bound: true,
        },
    }
}

/// One connection, until the far side closes it.
fn serve(stream: TcpStream) {
    static NAMESPACE: AtomicI64 = AtomicI64::new(1);
    let _ = stream.set_read_timeout(Some(SOON));
    let peer = duplex::public_key(&CLIENT_PRIVATE).unwrap();
    let Ok(mut channel) = duplex::accept(stream, &DAEMON_PRIVATE, peer) else {
        return;
    };
    while let Ok(bytes) = channel.receive.receive() {
        let Ok(call) = ControlCall::decode(bytes) else {
            break;
        };
        let reply = match call.request {
            Request::Hello(_) => Reply::Hello(DaemonStatus {
                instance: DAEMON_INSTANCE,
                phase: DaemonPhase::ControlReady,
                overlay_sqlite: Some("3.51.0".into()),
                store_sqlite: Some("3.51.0".into()),
                store_session: layerfs_protocol::daemon::StoreSession::Unknown,
                build: DaemonBuild::parse(&format!("unknown {}", "ab".repeat(32))).unwrap(),
            }),
            Request::MountNamedPlaced {
                workspace, branch, ..
            } => Reply::Bound {
                token: WorkspaceToken {
                    workspace,
                    namespace: NAMESPACE.fetch_add(1, Ordering::SeqCst),
                },
                binding: bound(&branch),
            },
            // A mount with a name and no explicit target sends `AttachNamed`; a
            // stand-in that does not answer it closes the connection.
            Request::AttachNamed { token, .. } | Request::AttachWith { token, .. } => {
                Reply::Ready(Box::new(ready(token)))
            }
            Request::EndSession => Reply::SessionEnded,
            _ => break,
        };
        let answer = Answer { id: call.id, reply }.encode().unwrap();
        if channel.send.send(&answer).is_err() {
            break;
        }
    }
}

fn private(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// The folders and records a running Sandbox `s1` with a daemon of Store
/// `shop` on `endpoint`, holding at most two Workspaces, leaves in `home`.
fn records(home: &Path, endpoint: SocketAddr) {
    let text = |value: &str| SdkValue::text(value);
    let directory = paths::sandbox_dir(home, "s1");
    let daemon = discovery::daemon_dir(&directory, "shop");
    let run = home.join("run");
    let workspace = directory.join("workspace");
    for path in [
        &directory,
        &directory.join("daemon"),
        &daemon,
        &run,
        &workspace,
    ] {
        private(path);
    }
    keys::save_daemon_keys(
        &daemon,
        &SdkValue::map([
            ("endpoint", text(&endpoint.to_string())),
            ("secret", SdkValue::Bytes(CLIENT_PRIVATE.to_vec())),
            (
                "peer",
                SdkValue::Bytes(duplex::public_key(&DAEMON_PRIVATE).unwrap().to_vec()),
            ),
            ("instance", SdkValue::Bytes(DAEMON_INSTANCE.to_vec())),
        ]),
    )
    .unwrap();
    let local = DaemonRecord::local(Local {
        platform: "test".to_owned(),
        name: "layerfs-00000000-s1".to_owned(),
        container: "ab".repeat(32),
        runtime: "process",
        uid: 1000,
        gid: 1000,
        directory: run.display().to_string(),
        process: None,
        port: None,
        image: "local".to_owned(),
        labels: Vec::new(),
        network: None,
    });
    write_record(
        &daemon.join("record.json"),
        &local.clone().of_store("shop", 2).to_record(),
    )
    .unwrap();
    write_record(
        &directory.join("record.json"),
        &SdkValue::map([
            ("layout", SdkValue::Int(4)),
            ("name", text("s1")),
            ("id", text("s1")),
            ("environment", local.to_record()),
            ("daemons", SdkValue::List(Vec::new())),
            ("machine", text(layerfs_home::names::HOST_MACHINE)),
        ]),
    )
    .unwrap();
}

/// The daemon of those records as this process reopens it: a recorded process
/// (here the test itself, which nothing stops) listening on `endpoint`.
fn running(home: &Path, endpoint: SocketAddr) -> layerfs_sandbox::Daemon {
    let record = LocalRecord {
        name: "layerfs-00000000-s1".to_owned(),
        pid: std::process::id(),
        start_time: 1,
        boot: None,
        port: endpoint.port(),
        labels: Vec::new(),
    };
    let id = ContainerId::parse(&"ab".repeat(32)).unwrap();
    let root = home.join("daemons");
    std::fs::create_dir(&root).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
    let provider = ProcessProvider::new(root).unwrap();
    let daemon = provider.reopen(id, &SandboxRecord::Local(record));
    layerfs_sandbox::Daemon::Process(daemon.unwrap())
}

fn mount(home: &Path, name: &str) -> Result<SdkValue, SdkRefusal> {
    let host = Host {
        home: home.to_owned(),
        store: "shop".to_owned(),
        project: "api".to_owned(),
        sandbox: Some("s1".to_owned()),
        store_record: None,
        store_path: None,
        deploy: None,
        postgresql: None,
        message: Message::Absent,
        started: None,
        reach_hint: None,
        others: Vec::new(),
    };
    let call = Call::Mount {
        io_uring: false,
        branch: Some("dev".to_owned()),
        name: Some(name.to_owned()),
        writeback: false,
        allow_other: false,
        workspaces: None,
        target: None,
        force: false,
        caller: None,
    };
    dispatch::call(host, call)
}

/// Holds this process's state of the recorded daemon of Store `shop` in `s1`
/// (dialling `endpoint`) in the registry and its environment; returns its folder.
fn held(home: &Path, endpoint: SocketAddr) -> std::path::PathBuf {
    let directory = paths::sandbox_dir(home, "s1");
    let dial = Dial {
        endpoint,
        secret: CLIENT_PRIVATE,
        peer: duplex::public_key(&DAEMON_PRIVATE).unwrap(),
        instance: DAEMON_INSTANCE,
    };
    SANDBOXES.lock().unwrap().insert(
        (directory.clone(), "shop".to_owned()),
        Arc::new(SandboxState {
            id: "s1".to_owned(),
            store: "shop".to_owned(),
            name: "layerfs-00000000-s1".to_owned(),
            directory: directory.clone(),
            runtime: None,
            daemon: Some(Box::new(running(home, endpoint))),
            workspaces: 2,
            identity: layerfs_sandbox::CommandIdentity {
                uid: 1000,
                gid: 1000,
            },
            controls: Controls::new(dial.open().unwrap(), dial),
            mounts: Default::default(),
        }),
    );
    let environment = layerfs_sandbox::backend::process::Sandbox::reopen_environment(
        home.join("run"),
        ContainerId::parse(&"ab".repeat(32)).unwrap(),
        Vec::new(),
    )
    .unwrap();
    ENVIRONMENTS.lock().unwrap().insert(
        directory.clone(),
        Arc::new(layerfs_sandbox::Sandbox::Process(environment)),
    );
    directory
}

/// Forgets what [`held`] put in this process's registry and environments.
fn release(directory: &Path) {
    SANDBOXES
        .lock()
        .unwrap()
        .remove(&(directory.to_owned(), "shop".to_owned()));
    ENVIRONMENTS.lock().unwrap().remove(directory);
}

#[test]
fn a_mount_asks_its_daemon_on_the_connection_held_to_it() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let made = connections.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            made.fetch_add(1, Ordering::SeqCst);
            std::thread::spawn(move || serve(stream));
        }
    });
    let home = std::env::temp_dir().join(format!("lfs-held-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    private(&home);
    records(&home, endpoint);
    let directory = held(&home, endpoint);
    for name in ["a", "b"] {
        mount(&home, name).unwrap();
        assert_eq!(connections.load(Ordering::SeqCst), 1, "mount {name}");
    }
    release(&directory);
    std::fs::remove_dir_all(home).unwrap();
}

/// A daemon record this build cannot read names nothing to dial: the look on
/// the held connection reads it as gone (so placement reclaims and replaces
/// it, not refuses), and a mount's folder turn counts it as no recorded
/// daemon. Its keys, which name the incarnation and endpoint, stay readable.
#[test]
fn a_held_look_reads_an_unreadable_daemon_record_as_gone() {
    use layerfs_sandbox::route::daemon::channel::pool::Heard;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || serve(stream));
        }
    });
    let home = std::env::temp_dir().join(format!("lfs-held-bad-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    private(&home);
    records(&home, endpoint);
    let directory = held(&home, endpoint);
    // a readable record is recorded for the turn, and the held state is used
    assert!(discovery::daemon_recorded(&directory, "shop"));
    // its record is not one this build reads; its keys are still readable
    std::fs::write(
        discovery::daemon_dir(&directory, "shop").join("record.json"),
        b"{ not json",
    )
    .unwrap();
    assert!(!discovery::daemon_recorded(&directory, "shop"));
    let (heard, state) = layerfs_sandbox::route::place::look(&directory, "shop").unwrap();
    assert!(
        state.is_none(),
        "no state of a daemon with an unreadable record"
    );
    match heard {
        Some(Heard::Gone(why)) => assert!(why.contains("not one this build reads"), "{why}"),
        other => panic!("expected gone, got {other:?}"),
    }
    release(&directory);
    std::fs::remove_dir_all(home).unwrap();
}
