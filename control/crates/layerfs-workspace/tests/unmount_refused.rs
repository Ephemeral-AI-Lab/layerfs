//! A normal unmount the daemon refused before any effect, through the
//! machine's own `workspace.unmount` and `workspace.commit` with their
//! unmount record: the Workspace still serves, so the next Commit and the
//! next unmount must reach the daemon instead of being answered from that
//! record.
//!
//! Nothing runs: a stand-in daemon answers Hello and Status, refuses a
//! normal Unmount and an untraced Commit `Failed`, answers a traced Commit
//! (`--detail`) beside its timing, ends a discarding Unmount,
//! and records what it was sent.
use layerfs_content::ObjectId;
use layerfs_history::{
    BranchId, BranchRecord, BranchSnapshot, CommitId, CommitOutcome, HistoryName, LayerId,
    LayerStackId, WorkspaceId,
};
use layerfs_home::{disk::paths, secret::keys};
use layerfs_protocol::daemon::{
    Activity, Answer, Call as ControlCall, ControlCode, ControlRefusal, DaemonPhase, DaemonStatus,
    MountPhase, MountReceipt, MountStatus, ReadyMount, Reply, Request, WorkspaceStatus,
    WorkspaceToken,
};
use layerfs_protocol::duplex;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::lifecycle::registry::{SandboxState, SANDBOXES};
use layerfs_sandbox::record::WorkspaceRecord;
use layerfs_sandbox::route::daemon::channel::pool::{Controls, Dial};
use layerfs_sandbox::route::machine::{Call, Host, Message};
use layerfs_workspace::route::dispatch;
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const CLIENT_PRIVATE: [u8; 32] = [2; 32];
const DAEMON_PRIVATE: [u8; 32] = [1; 32];
const DAEMON_INSTANCE: [u8; 32] = [3; 32];
const MOUNT: &str = "/workspaces/1";

/// The requests the stand-in was sent, by name, Hello and Status left out.
type Sent = Arc<Mutex<Vec<&'static str>>>;

fn token() -> WorkspaceToken {
    WorkspaceToken {
        workspace: WorkspaceId::from_authority([3; 32]).unwrap(),
        namespace: 7,
    }
}

fn status() -> WorkspaceStatus {
    let root = ObjectId::for_bytes(b"unmount refused root");
    let receipt = MountReceipt {
        mount: 1,
        root: 1,
        mount_id: 1,
        device_major: 0,
        device_minor: 1,
        abi_major: 7,
        abi_minor: 31,
        offered: u64::MAX,
        selected: 0,
        max_write: 1 << 17,
        max_readahead: 1 << 17,
        max_background: 1,
        congestion_threshold: 1,
        page_size: 4096,
        loops: 1,
        abort_bound: true,
    };
    WorkspaceStatus {
        token: token(),
        binding: BranchSnapshot {
            branch: BranchRecord {
                forked_from: None,
                id: BranchId::from_authority([1; 16]),
                stack: LayerStackId::from_authority([2; 16]),
                name: HistoryName::new("agent").unwrap(),
                base_layer: LayerId::from_bytes([0x32; 33]).unwrap(),
                head_commit: Some(CommitId::from_bytes([0x12; 33]).unwrap()),
            },
            head_root: Some(root),
            base_root: root,
            effective_root: root,
            scope: ObjectId::for_bytes(b"scope"),
            profile: layerfs_content::filesystem::profile_id(),
        },
        activity: Activity::Idle,
        epoch: 1,
        epoch_saturated: false,
        published: None,
        local: None,
        // a Status record carries an engine observation or its refusal
        local_failure: Some(refusal("observe")),
        kernel: Some(MountStatus {
            phase: MountPhase::Ready,
            ready: Some(ReadyMount {
                token: token(),
                directory: MOUNT.to_owned(),
                receipt,
            }),
            detached: false,
            work: None,
        }),
    }
}

fn refusal(phase: &str) -> ControlRefusal {
    refused_with(ControlCode::Failed, phase)
}

fn refused_with(code: ControlCode, phase: &str) -> ControlRefusal {
    ControlRefusal {
        code,
        phase: phase.to_owned(),
        moved: None,
        published: None,
        detail: format!("stand-in refusal at {phase}"),
    }
}

/// One connection, until the far side closes it (bounded by its read wait).
fn serve(stream: TcpStream, code: ControlCode, phase: &'static str, seen: &Sent) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let Ok(mut channel) = duplex::accept(
        stream,
        &DAEMON_PRIVATE,
        duplex::public_key(&CLIENT_PRIVATE).unwrap(),
    ) else {
        return;
    };
    while let Ok(bytes) = channel.receive.receive() {
        let Ok(call) = ControlCall::decode(bytes) else {
            break;
        };
        let note = |name| seen.lock().unwrap().push(name);
        let reply = match call.request {
            Request::Hello(_) => Reply::Hello(DaemonStatus {
                instance: DAEMON_INSTANCE,
                phase: DaemonPhase::ControlReady,
                overlay_sqlite: Some("3.51.0".into()),
                store_sqlite: Some("3.51.0".into()),
                store_session: layerfs_protocol::daemon::StoreSession::Unknown,
                build: layerfs_protocol::daemon::DaemonBuild {
                    stamp: "unknown".to_owned(),
                    sha256: [0; 32],
                },
            }),
            Request::Status(_) => Reply::Status(Box::new(status())),
            Request::Unmount(control) if control.discard => {
                note("discard");
                Reply::Unmounted(control.token)
            }
            Request::Unmount(_) => {
                note("unmount");
                Reply::Refused(refused_with(code, phase))
            }
            Request::ForceUnmount { .. } => {
                note("force");
                Reply::Refused(refused_with(code, phase))
            }
            Request::Commit(_) => {
                note("commit");
                Reply::Refused(refusal("commit:writeback"))
            }
            Request::Observed {
                traced: true,
                request,
                ..
            } => match *request {
                // `--detail`: the Commit's own reply beside its telemetry
                Request::Commit(_) => {
                    note("detail");
                    Reply::Observed {
                        reply: Box::new(Reply::Committed(CommitOutcome::UpToDate {
                            head: None,
                            root: ObjectId::for_bytes(b"unmount refused root"),
                        })),
                        telemetry: SdkValue::map([(
                            "timing",
                            SdkValue::map([("nodes", SdkValue::List(vec![commit_node()]))]),
                        )]),
                    }
                }
                _ => break,
            },
            Request::EndSession => Reply::SessionEnded,
            _ => break,
        };
        let answer = Answer { id: call.id, reply }.encode().unwrap();
        if channel.send.send(&answer).is_err() {
            break;
        }
    }
}

fn private(directory: &Path) {
    std::fs::create_dir_all(directory).unwrap();
    std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700)).unwrap();
}

fn host(home: &Path) -> Host {
    Host {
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
    }
}

/// A home whose Sandbox `s1` has one recorded Workspace, live in this
/// process against a stand-in daemon that refuses a normal or forced unmount
/// with `code` at `phase`.
fn mounted(code: ControlCode, phase: &'static str) -> (PathBuf, Sent) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    let sent: Sent = Arc::default();
    let seen = sent.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let seen = seen.clone();
            std::thread::spawn(move || serve(stream, code, phase, &seen));
        }
    });
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let home = std::env::temp_dir().join(format!(
        "lfs-unmref-{}-{}-{}",
        phase.replace(':', "-"),
        std::process::id(),
        seq,
    ));
    let _ = std::fs::remove_dir_all(&home);
    private(&home);
    let directory = paths::sandbox_dir(&home, "s1");
    private(&directory);
    private(&directory.join("workspace"));
    let daemon_dir = layerfs_sandbox::record::discovery::daemon_dir(&directory, "shop");
    private(&directory.join("daemon"));
    private(&daemon_dir);
    let text = |value: &str| SdkValue::text(value);
    keys::save_daemon_keys(
        &daemon_dir,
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
    layerfs_home::record::file::write_record(
        &directory.join("record.json"),
        &SdkValue::map([
            ("layout", SdkValue::Int(4)),
            ("name", text("s1")),
            (
                "daemons",
                SdkValue::List(vec![SdkValue::map([
                    ("store", text("shop")),
                    ("workspaces", SdkValue::Int(4)),
                    ("state", text("started")),
                ])]),
            ),
            ("machine", text(layerfs_home::names::HOST_MACHINE)),
            ("id", text("s-1")),
        ]),
    )
    .unwrap();
    let id = layerfs_protocol::sdk::hex(&token().workspace.to_bytes());
    WorkspaceRecord::mounted(
        id.clone(),
        None,
        ("api", "shop"),
        ("agent", MOUNT),
        token().namespace,
    )
    .write(&directory.join("workspace").join(format!("{id}.json")))
    .unwrap();
    let dial = Dial {
        endpoint,
        secret: CLIENT_PRIVATE,
        peer: duplex::public_key(&DAEMON_PRIVATE).unwrap(),
        instance: DAEMON_INSTANCE,
    };
    let directory = layerfs_sandbox::record::discovery::sandbox_dir(&host(&home)).unwrap();
    let state = Arc::new(SandboxState {
        id: "s1".to_owned(),
        store: "shop".to_owned(),
        name: "layerfs-00000000-s1".to_owned(),
        directory: directory.clone(),
        runtime: None,
        daemon: None,
        workspaces: 4,
        identity: layerfs_sandbox::CommandIdentity {
            uid: 1000,
            gid: 1000,
        },
        controls: Controls::new(dial.open().unwrap(), dial),
        mounts: Default::default(),
    });
    SANDBOXES
        .lock()
        .unwrap()
        .insert((directory, "shop".to_owned()), state);
    (home, sent)
}

/// The daemon's timing node of a Commit that took 123 microseconds.
fn commit_node() -> SdkValue {
    SdkValue::List(vec![
        SdkValue::text("commit"),
        SdkValue::Int(-1),
        SdkValue::Int(123),
        SdkValue::text("ok"),
        SdkValue::Bool(false),
    ])
}
fn unmount(home: &Path, discard: bool) -> Result<SdkValue, SdkRefusal> {
    dispatch::call(
        host(home),
        Call::Unmount {
            path: Some(MOUNT.to_owned()),
            discard: Some(discard),
            force: None,
        },
    )
}
fn commit(home: &Path, detail: bool) -> Result<SdkValue, SdkRefusal> {
    dispatch::call(
        host(home),
        Call::Commit {
            path: Some(MOUNT.to_owned()),
            force: None,
            expected: None,
            caller: None,
            detail,
        },
    )
}
fn phase_of(answer: &Result<SdkValue, SdkRefusal>) -> (String, Option<String>) {
    let refused = answer.as_ref().expect_err("refused");
    (
        refused.code.clone(),
        refused.detail.get_text("phase").map(str::to_owned),
    )
}

/// After each refusal before any effect, the Commit and the discarding
/// unmount that follow are sent to the daemon.
#[test]
fn a_refusal_before_any_effect_leaves_the_workspace_usable() {
    for phase in ["unmount:drain", "unmount:writeback"] {
        let (home, sent) = mounted(ControlCode::Failed, phase);
        let refused = unmount(&home, false);
        assert_eq!(
            phase_of(&refused),
            ("Failed".to_owned(), Some(phase.to_owned())),
            "{refused:?}"
        );
        let committed = commit(&home, false);
        assert_eq!(
            phase_of(&committed),
            ("Failed".to_owned(), Some("commit:writeback".to_owned())),
            "{phase}: the Commit reaches the daemon: {committed:?}"
        );
        let discarded = unmount(&home, true);
        assert!(
            discarded.is_ok(),
            "{phase}: the discarding unmount reaches the daemon: {discarded:?}"
        );
        assert_eq!(
            *sent.lock().unwrap(),
            ["unmount", "commit", "discard"],
            "{phase}"
        );
        SANDBOXES
            .lock()
            .unwrap()
            .retain(|(directory, _), _| !directory.starts_with(&home));
        std::fs::remove_dir_all(home).unwrap();
    }
}

/// A refusal for retained Commit custody comes before any effect too: a
/// normal unmount whose one resolution did not settle it (`Unknown` at
/// `admission`, both mount kinds) and a forced one without the relinquishment
/// (`force:custody`). The daemon still serves the Workspace, so the Commit that
/// resolves the custody and a later discarding unmount must reach it.
#[test]
fn a_custody_refusal_leaves_the_next_call_reaching_the_daemon() {
    for (phase, force, first) in [
        ("admission", false, "unmount"),
        ("force:custody", true, "force"),
    ] {
        let (home, sent) = mounted(ControlCode::Unknown, phase);
        let refused = dispatch::call(
            host(&home),
            Call::Unmount {
                path: Some(MOUNT.to_owned()),
                discard: Some(false),
                force: Some(force),
            },
        );
        // the daemon's own answer, as it came
        assert_eq!(
            phase_of(&refused),
            ("Unknown".to_owned(), Some(phase.to_owned())),
            "{refused:?}"
        );
        let committed = commit(&home, false);
        assert_eq!(
            phase_of(&committed),
            ("Failed".to_owned(), Some("commit:writeback".to_owned())),
            "{phase}: the Commit reaches the daemon: {committed:?}"
        );
        let discarded = unmount(&home, true);
        assert!(
            discarded.is_ok(),
            "{phase}: the discarding unmount reaches the daemon: {discarded:?}"
        );
        assert_eq!(
            *sent.lock().unwrap(),
            [first, "commit", "discard"],
            "{phase}"
        );
        SANDBOXES
            .lock()
            .unwrap()
            .retain(|(directory, _), _| !directory.starts_with(&home));
        std::fs::remove_dir_all(home).unwrap();
    }
}

/// `--detail`: the Commit travels as one traced observation, and the
/// timing the daemon answers beside it becomes the answer's `timings`, which
/// the call's row keeps beside the Commit's own answer.
#[test]
fn a_detailed_commit_is_answered_with_its_timings() {
    let (home, sent) = mounted(ControlCode::Failed, "unmount:kernel");
    let answered = commit(&home, true).unwrap();
    assert_eq!(*sent.lock().unwrap(), ["detail"]);
    assert_eq!(answered.get_text("kind"), Some("UpToDate"), "{answered:?}");
    let timings = answered.get("timings").expect("timings");
    assert_eq!(timings.get_int("total_us"), Some(123), "{answered:?}");
    let row = layerfs_workspace::answers::committed(&answered);
    assert_eq!(row.get("timings"), Some(timings), "{row:?}");
    assert_eq!(row.get("unchanged"), Some(&SdkValue::Bool(true)), "{row:?}");
    SANDBOXES
        .lock()
        .unwrap()
        .retain(|(directory, _), _| !directory.starts_with(&home));
    std::fs::remove_dir_all(home).unwrap();
}

/// A `Busy` unmount at `unmount:kernel` attaches the mount `path` in `next`
/// so the caller can name `lsof +D <path>`, and leaves the Workspace usable.
#[test]
fn a_busy_kernel_unmount_attaches_mount_path_and_leaves_workspace_usable() {
    let (home, sent) = mounted(ControlCode::Busy, "unmount:kernel");
    let refused = unmount(&home, false).expect_err("busy");
    assert_eq!(refused.code, "Busy");
    assert_eq!(refused.detail.get_text("phase"), Some("unmount:kernel"));
    assert_eq!(
        refused
            .detail
            .get("next")
            .and_then(|next| next.get_text("path")),
        Some(MOUNT),
        "{refused:?}"
    );
    let discarded = unmount(&home, true);
    assert!(
        discarded.is_ok(),
        "the discarding unmount reaches the daemon: {discarded:?}"
    );
    assert_eq!(*sent.lock().unwrap(), ["unmount", "discard"]);
    SANDBOXES
        .lock()
        .unwrap()
        .retain(|(directory, _), _| !directory.starts_with(&home));
    std::fs::remove_dir_all(home).unwrap();
}

const EMPTY_SHA256: [u8; 32] = [
    0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f, 0xb9, 0x24,
    0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95, 0x99, 0x1b, 0x78, 0x52, 0xb8, 0x55,
];

#[derive(Default)]
struct MountControl {
    pause_name: Option<String>,
    paused_tx: Option<std::sync::mpsc::Sender<()>>,
    release: Option<Arc<(Mutex<bool>, std::sync::Condvar)>>,
    held_total: Option<i64>,
    unmount_calls: Option<Arc<std::sync::atomic::AtomicUsize>>,
}

fn serve_mount_daemon(stream: TcpStream, control: Arc<MountControl>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let Ok(mut channel) = duplex::accept(
        stream,
        &DAEMON_PRIVATE,
        duplex::public_key(&CLIENT_PRIVATE).unwrap(),
    ) else {
        return;
    };
    let mut last_bound_ns: i64 = 10;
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
                build: layerfs_protocol::daemon::DaemonBuild {
                    stamp: "unknown".to_owned(),
                    sha256: EMPTY_SHA256,
                },
            }),
            Request::Status(tok) => {
                let mut st = status();
                st.token = tok;
                Reply::Status(Box::new(st))
            }
            Request::MountNamed {
                workspace, branch, ..
            }
            | Request::MountNamedPlaced {
                workspace, branch, ..
            } => {
                last_bound_ns += 1;
                let tok = WorkspaceToken {
                    workspace,
                    namespace: last_bound_ns,
                };
                let root = ObjectId::for_bytes(b"mount root");
                let binding = BranchSnapshot {
                    branch: BranchRecord {
                        forked_from: None,
                        id: BranchId::from_authority([1; 16]),
                        stack: LayerStackId::from_authority([2; 16]),
                        name: layerfs_history::HistoryName::new(&branch).unwrap(),
                        base_layer: LayerId::from_bytes([0x32; 33]).unwrap(),
                        head_commit: Some(CommitId::from_bytes([0x12; 33]).unwrap()),
                    },
                    head_root: Some(root),
                    base_root: root,
                    effective_root: root,
                    scope: ObjectId::for_bytes(b"scope"),
                    profile: layerfs_content::filesystem::profile_id(),
                };
                Reply::Bound {
                    token: tok,
                    binding,
                }
            }
            Request::AttachNamed { token, name } => {
                let name = name.as_str();
                if control.pause_name.as_deref() == Some(name) {
                    if let Some(tx) = &control.paused_tx {
                        let _ = tx.send(());
                    }
                    if let Some(pair) = &control.release {
                        let (lock, cvar) = &**pair;
                        let mut released = lock.lock().unwrap();
                        while !*released {
                            released = cvar.wait(released).unwrap();
                        }
                    }
                }
                let mut receipt = status().kernel.unwrap().ready.unwrap().receipt;
                receipt.mount = token.namespace as u64;
                receipt.root = 1;
                Reply::Ready(Box::new(ReadyMount {
                    token,
                    directory: format!("/workspaces/{name}"),
                    receipt,
                }))
            }
            Request::AttachWith { token, name, .. } => {
                let label = name.unwrap_or_else(|| token.namespace.to_string());
                if control.pause_name.as_deref() == Some(label.as_str()) {
                    if let Some(tx) = &control.paused_tx {
                        let _ = tx.send(());
                    }
                    if let Some(pair) = &control.release {
                        let (lock, cvar) = &**pair;
                        let mut released = lock.lock().unwrap();
                        while !*released {
                            released = cvar.wait(released).unwrap();
                        }
                    }
                }
                let mut receipt = status().kernel.unwrap().ready.unwrap().receipt;
                receipt.mount = token.namespace as u64;
                receipt.root = 1;
                Reply::Ready(Box::new(ReadyMount {
                    token,
                    directory: format!("/workspaces/{label}"),
                    receipt,
                }))
            }
            Request::Attach(token) => {
                let mut receipt = status().kernel.unwrap().ready.unwrap().receipt;
                receipt.mount = token.namespace as u64;
                receipt.root = 1;
                Reply::Ready(Box::new(ReadyMount {
                    token,
                    directory: format!("/workspaces/{}", token.namespace),
                    receipt,
                }))
            }
            Request::Locate(_) => Reply::Refused(refused_with(ControlCode::Missing, "admission")),
            Request::Unmount(unmount) => {
                if let Some(calls) = &control.unmount_calls {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                Reply::Unmounted(unmount.token)
            }
            Request::Sdk(sdk)
                if sdk.method == layerfs_sandbox::route::daemon::channel::operator::HELD =>
            {
                let total = control.held_total.unwrap_or(0);
                Reply::Sdk(SdkValue::map([("total", SdkValue::Int(total))]))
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

fn setup_host_mount_fixture(
    tag: &str,
    workspaces_k: u32,
    control: MountControl,
) -> (PathBuf, PathBuf, Host) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    let control = Arc::new(control);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let control = control.clone();
            std::thread::spawn(move || serve_mount_daemon(stream, control));
        }
    });
    let home = std::env::temp_dir().join(format!("lfs-mnt-conc-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    private(&home);
    let home = std::fs::canonicalize(&home).expect("canonicalize temp home");
    let host_name = layerfs_home::names::HOST_ENVIRONMENT;
    let dummy_bin = home.join("layerfs-daemon");
    std::fs::write(&dummy_bin, b"").unwrap();
    let mut host = Host {
        home: home.clone(),
        store: "shop".to_owned(),
        project: "api".to_owned(),
        sandbox: Some(host_name.to_owned()),
        store_record: None,
        store_path: None,
        deploy: Some(layerfs_sandbox::route::machine::Deploy {
            daemon: Some(dummy_bin.display().to_string()),
            ..Default::default()
        }),
        postgresql: None,
        message: Message::Absent,
        started: None,
        reach_hint: None,
        others: Vec::new(),
    };
    let directory = paths::sandbox_dir(&home, host_name);
    private(&directory);
    private(&directory.join("workspace"));
    let daemon_dir = layerfs_sandbox::record::discovery::daemon_dir(&directory, "shop");
    private(&directory.join("daemon"));
    private(&daemon_dir);
    let text = |value: &str| SdkValue::text(value);
    keys::save_daemon_keys(
        &daemon_dir,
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
    let env_name =
        layerfs_sandbox::lifecycle::serve::sandbox_name(host.deploy(), host_name).unwrap();
    let env_dir = paths::run_root(&home).join(&env_name);
    private(&env_dir);
    std::fs::write(
        env_dir.join("owner"),
        std::fs::canonicalize(&directory)
            .unwrap()
            .as_os_str()
            .as_encoded_bytes(),
    )
    .unwrap();
    let daemon_run = env_dir.join("daemon").join("shop");
    private(&env_dir.join("daemon"));
    private(&daemon_run);
    let (start, boot) = layerfs_home::record::process::me().unwrap();
    let proc_tuple = Some((std::process::id(), start, format!("{boot:032x}")));
    let platform = if cfg!(target_os = "macos") {
        "macos".to_owned()
    } else {
        "linux".to_owned()
    };
    let local_env = |dir: &Path, process: Option<(u32, u64, String)>| {
        layerfs_sandbox::record::DaemonRecord::local(layerfs_sandbox::record::Local {
            platform: platform.clone(),
            name: env_name.clone(),
            container: "ab".repeat(32),
            runtime: "process",
            uid: layerfs_home::lock::flock::euid(),
            gid: layerfs_home::lock::flock::egid(),
            directory: dir.display().to_string(),
            port: process.as_ref().map(|_| endpoint.port()),
            process,
            image: "local".to_owned(),
            labels: Vec::new(),
            network: None,
        })
    };
    let daemon_record = local_env(&daemon_run, proc_tuple).of_store("shop", workspaces_k);
    layerfs_home::record::file::write_record(
        &daemon_dir.join("record.json"),
        &daemon_record.to_record(),
    )
    .unwrap();
    layerfs_home::record::file::write_record(
        &directory.join("record.json"),
        &SdkValue::map([
            ("layout", SdkValue::Int(4)),
            ("name", text(host_name)),
            (
                "daemons",
                SdkValue::List(vec![SdkValue::map([
                    ("store", text("shop")),
                    ("workspaces", SdkValue::Int(i64::from(workspaces_k))),
                    ("state", text("started")),
                ])]),
            ),
            ("machine", text(layerfs_home::names::HOST_MACHINE)),
            ("id", text("s-host")),
            ("runtime", text("process")),
            ("environment", local_env(&env_dir, None).to_record()),
        ]),
    )
    .unwrap();
    host.store_record = None;
    (home, directory, host)
}

fn cleanup_host_fixture(home: PathBuf, directory: PathBuf) {
    SANDBOXES
        .lock()
        .unwrap()
        .retain(|(dir, _), _| dir != &directory && !dir.starts_with(&home));
    layerfs_sandbox::lifecycle::registry::forget(&directory).unwrap();
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn concurrent_mounts_with_different_names_do_not_serialize() {
    let (paused_tx, paused_rx) = std::sync::mpsc::channel();
    let release = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let (home, directory, host) = setup_host_mount_fixture(
        "diff-names",
        8,
        MountControl {
            pause_name: Some("ws1".to_owned()),
            paused_tx: Some(paused_tx),
            release: Some(release.clone()),
            ..MountControl::default()
        },
    );
    let host1 = host.clone();
    let t1 = std::thread::spawn(move || {
        layerfs_workspace::machine::serve::mount(
            &host1,
            Some("agent"),
            Some("ws1"),
            ((false, false), false, Some(8), None),
            None,
        )
    });
    paused_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("ws1 did not enter daemon attach");

    // While ws1 is stalled inside Attach, ws2 must complete without waiting on serve.lock.
    let res2 = layerfs_workspace::machine::serve::mount(
        &host,
        Some("agent"),
        Some("ws2"),
        ((false, false), false, Some(8), None),
        None,
    );
    assert!(
        res2.is_ok(),
        "ws2 must finish while ws1 is attaching: {res2:?}"
    );

    {
        let (lock, cvar) = &*release;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    }
    let res1 = t1.join().unwrap();
    assert!(res1.is_ok(), "ws1 should also finish: {res1:?}");

    let mut names: Vec<String> = layerfs_sandbox::record::discovery::workspaces(&directory)
        .unwrap()
        .into_iter()
        .filter_map(|(_, r)| r.name().map(str::to_owned))
        .collect();
    names.sort();
    assert_eq!(names, ["ws1", "ws2"]);
    assert!(
        layerfs_sandbox::record::mount_guard::reap_and_list(&directory)
            .unwrap()
            .is_empty()
    );
    cleanup_host_fixture(home, directory);
}

#[test]
fn concurrent_mounts_with_same_name_strictly_allow_one_and_refuse_exists() {
    let (paused_tx, paused_rx) = std::sync::mpsc::channel();
    let release = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let (home, directory, host) = setup_host_mount_fixture(
        "same-name",
        8,
        MountControl {
            pause_name: Some("dup".to_owned()),
            paused_tx: Some(paused_tx),
            release: Some(release.clone()),
            ..MountControl::default()
        },
    );
    let host1 = host.clone();
    let t1 = std::thread::spawn(move || {
        layerfs_workspace::machine::serve::mount(
            &host1,
            Some("agent"),
            Some("dup"),
            ((false, false), false, Some(8), None),
            None,
        )
    });
    paused_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("dup did not enter daemon attach");

    let refused = layerfs_workspace::machine::serve::mount(
        &host,
        Some("agent"),
        Some("dup"),
        ((false, false), false, Some(8), None),
        None,
    )
    .expect_err("duplicate in-flight name must fail with Exists");
    assert_eq!(refused.code, "Exists", "{refused:?}");

    {
        let (lock, cvar) = &*release;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    }
    assert!(t1.join().unwrap().is_ok());

    // Also test a barrier-synchronized unpaused concurrent race on the same name.
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let (b1, b2) = (barrier.clone(), barrier);
    let (h1, h2) = (host.clone(), host.clone());
    let r1 = std::thread::spawn(move || {
        b1.wait();
        layerfs_workspace::machine::serve::mount(
            &h1,
            Some("agent"),
            Some("race"),
            ((false, false), false, Some(8), None),
            None,
        )
    });
    let r2 = std::thread::spawn(move || {
        b2.wait();
        layerfs_workspace::machine::serve::mount(
            &h2,
            Some("agent"),
            Some("race"),
            ((false, false), false, Some(8), None),
            None,
        )
    });
    let results = [r1.join().unwrap(), r2.join().unwrap()];
    let ok_count = results.iter().filter(|r| r.is_ok()).count();
    let exists_count = results
        .iter()
        .filter(|r| matches!(r, Err(err) if err.code == "Exists"))
        .count();
    assert_eq!(ok_count, 1, "race results: {results:?}");
    assert_eq!(exists_count, 1, "race results: {results:?}");

    cleanup_host_fixture(home, directory);
}

#[test]
fn crashed_mounting_placeholder_is_reclaimed_by_next_mount() {
    let (home, directory, host) =
        setup_host_mount_fixture("crashed-mounting", 1, MountControl::default());

    let mut stale = layerfs_sandbox::record::mount_guard::MountingRecord::new(
        "aa".repeat(32),
        "shop".to_owned(),
        Some("stale".to_owned()),
        "api".to_owned(),
        Some("agent".to_owned()),
    );
    stale.admitted = true;
    stale.owner = SdkValue::Map(vec![
        ("pid".to_owned(), SdkValue::Int(999_999)),
        ("pid_start".to_owned(), SdkValue::text("1")),
    ]);
    let stale_path = layerfs_sandbox::record::mount_guard::path(&directory, &stale.id);
    layerfs_home::disk::write_entity(&stale_path, &stale.encode()).unwrap();
    assert!(stale_path.exists());

    // Even with K = 1 and the same name, the dead Mounting placeholder is reaped cleanly.
    let res = layerfs_workspace::machine::serve::mount(
        &host,
        Some("agent"),
        Some("stale"),
        ((false, false), false, Some(1), None),
        None,
    );
    assert!(
        res.is_ok(),
        "next mount must reclaim crashed placeholder: {res:?}"
    );
    assert!(!stale_path.exists(), "stale placeholder must be removed");
    assert_eq!(
        layerfs_sandbox::record::discovery::workspaces(&directory)
            .unwrap()
            .len(),
        1
    );
    cleanup_host_fixture(home, directory);
}

#[test]
fn concurrent_mount_enforces_capacity_k_across_in_flight_mounts() {
    let (paused_tx, paused_rx) = std::sync::mpsc::channel();
    let release = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let (home, directory, host) = setup_host_mount_fixture(
        "cap-k",
        1,
        MountControl {
            pause_name: Some("cap1".to_owned()),
            paused_tx: Some(paused_tx),
            release: Some(release.clone()),
            ..MountControl::default()
        },
    );
    let host1 = host.clone();
    let t1 = std::thread::spawn(move || {
        layerfs_workspace::machine::serve::mount(
            &host1,
            Some("agent"),
            Some("cap1"),
            ((false, false), false, Some(1), None),
            None,
        )
    });
    paused_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("cap1 did not enter daemon attach");

    let refused = layerfs_workspace::machine::serve::mount(
        &host,
        Some("agent"),
        Some("cap2"),
        ((false, false), false, Some(1), None),
        None,
    )
    .expect_err("second mount past K=1 must fail Capacity while cap1 is in flight");
    assert_eq!(refused.code, "Capacity", "{refused:?}");

    {
        let (lock, cvar) = &*release;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    }
    assert!(t1.join().unwrap().is_ok());
    cleanup_host_fixture(home, directory);
}

#[test]
fn mount_refuses_without_orphan_record_when_daemon_reclaimed_or_replaced_before_save() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    for (tag, replace_instance) in [("reclaimed", false), ("replaced", true)] {
        let (paused_tx, paused_rx) = std::sync::mpsc::channel();
        let release = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let unmount_calls = Arc::new(AtomicUsize::new(0));
        let (home, directory, host) = setup_host_mount_fixture(
            tag,
            8,
            MountControl {
                pause_name: Some("race-b".to_owned()),
                paused_tx: Some(paused_tx),
                release: Some(release.clone()),
                held_total: Some(0),
                unmount_calls: Some(unmount_calls.clone()),
            },
        );
        let host1 = host.clone();
        let t1 = std::thread::spawn(move || {
            layerfs_workspace::machine::serve::mount(
                &host1,
                Some("agent"),
                Some("race-b"),
                ((false, false), false, Some(8), None),
                None,
            )
        });
        paused_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("race-b did not enter daemon attach");

        // Simulate concurrent reclaim_daemon (deletion or restart with a new instance)
        // after Attach started and before final save_workspace acquires serve.lock.
        let daemon_dir = layerfs_sandbox::record::discovery::daemon_dir(&directory, "shop");
        if replace_instance {
            let mut existing = keys::daemon_keys(&daemon_dir).unwrap().unwrap();
            if let SdkValue::Map(fields) = &mut existing {
                for (key, value) in fields.iter_mut() {
                    if key == "instance" {
                        *value = SdkValue::Bytes([0x55; 32].to_vec());
                    }
                }
            }
            keys::save_daemon_keys(&daemon_dir, &existing).unwrap();
        } else {
            layerfs_sandbox::record::discovery::forget_daemon(&directory, "shop").unwrap();
        }

        {
            let (lock, cvar) = &*release;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        let refusal = t1
            .join()
            .unwrap()
            .expect_err("mount must refuse when daemon was reclaimed/replaced before save");
        assert_eq!(refusal.code, "Unavailable", "{tag}: {refusal:?}");
        assert!(
            refusal.detail.get_bool("daemon"),
            "{tag}: expected daemon=true: {refusal:?}"
        );
        assert!(
            refusal
                .detail
                .get_bool(layerfs_sandbox::route::place::PLACED),
            "{tag}: expected placed=true: {refusal:?}"
        );
        assert!(
            layerfs_sandbox::record::discovery::workspaces(&directory)
                .unwrap()
                .is_empty(),
            "{tag}: must not write orphan workspace .json"
        );
        assert!(
            layerfs_sandbox::record::mount_guard::reap_and_list(&directory)
                .unwrap()
                .is_empty(),
            "{tag}: must remove .mounting placeholder on stale-daemon refusal"
        );
        assert!(
            unmount_calls.load(Ordering::SeqCst) >= 1,
            "{tag}: expected best-effort cleanup unmount on superseded daemon"
        );
        cleanup_host_fixture(home, directory);
    }
}

#[test]
fn other_build_without_force_refuses_busy_while_in_flight_mounting_or_bound_workspace_exists() {
    // Case 1: active in-flight .mounting placeholder for the same Store (no .json yet).
    {
        let (home, directory, host) = setup_host_mount_fixture(
            "other-build-mounting",
            8,
            MountControl {
                held_total: Some(0),
                ..MountControl::default()
            },
        );
        // Make deploy.daemon differ from EMPTY_SHA256 so the running stand-in is OtherBuild.
        std::fs::write(home.join("layerfs-daemon"), b"newer-build-bytes").unwrap();
        let mut in_flight = layerfs_sandbox::record::mount_guard::MountingRecord::new(
            "bb".repeat(32),
            "shop".to_owned(),
            Some("inflight-ws".to_owned()),
            "api".to_owned(),
            Some("agent".to_owned()),
        );
        in_flight.admitted = true;
        let in_flight_path = layerfs_sandbox::record::mount_guard::path(&directory, &in_flight.id);
        layerfs_home::disk::write_entity(&in_flight_path, &in_flight.encode()).unwrap();

        let refusal = layerfs_workspace::machine::serve::mount(
            &host,
            Some("agent"),
            Some("new-ws"),
            ((false, false), false, Some(8), None),
            None,
        )
        .expect_err("OtherBuild without --force must refuse Busy while another mount is in flight");
        assert_eq!(refusal.code, "Busy", "{refusal:?}");
        assert!(
            refusal.message.contains("host:inflight-ws"),
            "expected in-flight workspace in message: {refusal:?}"
        );
        assert!(
            layerfs_sandbox::record::discovery::daemon_record(&directory, "shop")
                .unwrap()
                .is_some(),
            "running OtherBuild daemon must NOT be reclaimed without --force"
        );
        assert!(
            in_flight_path.exists(),
            "other mount's .mounting placeholder must stay intact"
        );
        // Only the planted in-flight placeholder remains (caller's own placeholder was dropped).
        let remaining = layerfs_sandbox::record::mount_guard::reap_and_list(&directory).unwrap();
        assert_eq!(remaining.len(), 1, "{remaining:?}");
        assert_eq!(remaining[0].id, in_flight.id);
        cleanup_host_fixture(home, directory);
    }

    // Case 2: daemon holds an unrecorded bound Workspace (HELD total > 0, no .json, no other .mounting).
    {
        let (home, directory, host) = setup_host_mount_fixture(
            "other-build-held",
            8,
            MountControl {
                held_total: Some(1),
                ..MountControl::default()
            },
        );
        std::fs::write(home.join("layerfs-daemon"), b"newer-build-bytes").unwrap();
        let refusal = layerfs_workspace::machine::serve::mount(
            &host,
            Some("agent"),
            Some("new-ws"),
            ((false, false), false, Some(8), None),
            None,
        )
        .expect_err("OtherBuild without --force must refuse Busy when daemon HELD total > 0");
        assert_eq!(refusal.code, "Busy", "{refusal:?}");
        assert!(
            layerfs_sandbox::record::discovery::daemon_record(&directory, "shop")
                .unwrap()
                .is_some(),
            "running OtherBuild daemon holding a bound Workspace must NOT be reclaimed without --force"
        );
        assert!(
            layerfs_sandbox::record::mount_guard::reap_and_list(&directory)
                .unwrap()
                .is_empty(),
            "caller's .mounting placeholder must be cleaned up on refusal"
        );
        cleanup_host_fixture(home, directory);
    }
}
