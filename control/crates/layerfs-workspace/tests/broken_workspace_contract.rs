//! Acceptance checks for broken-Workspace refusals, `unmount_guard`
//! non-persistence of `workspace:broken`, and consistent `broken`/`failed`/
//! `--discard --force` status projections.
use layerfs_content::ObjectId;
use layerfs_history::{
    BranchId, BranchRecord, BranchSnapshot, CommitId, HistoryName, LayerId, LayerStackId,
    WorkspaceId,
};
use layerfs_home::reply::state::{Reason, State};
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
use layerfs_sandbox::route::daemon::refusal::refusal as daemon_refusal;
use layerfs_sandbox::route::machine::{Call, Host, Message};
use layerfs_sandbox::status::state as sandbox_state;
use layerfs_sandbox::{OperationCause, OperationFailure};
use layerfs_workspace::answers;
use layerfs_workspace::machine::values;
use layerfs_workspace::route::{dispatch, send};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const CLIENT_PRIVATE: [u8; 32] = [0x12; 32];
const DAEMON_PRIVATE: [u8; 32] = [0x21; 32];
const DAEMON_INSTANCE: [u8; 32] = [0x31; 32];
const MOUNT: &str = "/workspaces/agent";
const CAUSE: &str = "database disk image is malformed";
const EXPECTED_FIX: &str = "layerfs workspace unmount s1:agent --discard --force";

type Sent = Arc<Mutex<Vec<&'static str>>>;

fn token() -> WorkspaceToken {
    WorkspaceToken {
        workspace: WorkspaceId::from_authority([0x41; 32]).unwrap(),
        namespace: 9,
    }
}

fn broken_refusal() -> ControlRefusal {
    ControlRefusal {
        code: ControlCode::Failed,
        phase: "workspace:broken".to_owned(),
        moved: None,
        published: None,
        detail: CAUSE.to_owned(),
    }
}

fn broken_status(activity: Activity) -> WorkspaceStatus {
    let root = ObjectId::for_bytes(b"broken-contract-root");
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
        activity,
        epoch: 1,
        epoch_saturated: false,
        published: None,
        local: None,
        local_failure: Some(ControlRefusal {
            code: ControlCode::Failed,
            phase: "observe".to_owned(),
            moved: None,
            published: None,
            detail: CAUSE.to_owned(),
        }),
        broken: Some(CAUSE.to_owned()),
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

fn serve(stream: TcpStream, seen: &Sent) {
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
                store_session: layerfs_protocol::daemon::StoreSession::Open,
                build: layerfs_protocol::daemon::DaemonBuild {
                    stamp: "unknown".to_owned(),
                    sha256: [0; 32],
                },
            }),
            Request::Status(_) => Reply::Status(Box::new(broken_status(Activity::Uncertain))),
            Request::Commit(_) => {
                note("commit");
                Reply::Refused(broken_refusal())
            }
            Request::Attach(_) | Request::AttachNamed { .. } | Request::AttachWith { .. } => {
                note("attach");
                Reply::Refused(broken_refusal())
            }
            Request::Unmount(control) if control.discard => {
                note("discard");
                Reply::Unmounted(control.token)
            }
            Request::Unmount(_) => {
                note("unmount");
                Reply::Refused(broken_refusal())
            }
            Request::ForceUnmount { token, .. } => {
                note("force");
                Reply::Unmounted(token)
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

fn mounted() -> (PathBuf, Sent) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    let sent: Sent = Arc::default();
    let seen = sent.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let seen = seen.clone();
            std::thread::spawn(move || serve(stream, &seen));
        }
    });
    let home = std::env::temp_dir().join(format!("lfs-broken-contract-{}", std::process::id()));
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

fn assert_broken_refusal_with_fix(refused: &SdkRefusal, context: &str) {
    assert_eq!(refused.code, "Failed", "{context}: {refused:?}");
    assert_eq!(
        refused.detail.get_text("phase"),
        Some("workspace:broken"),
        "{context}: {refused:?}"
    );
    assert_eq!(
        refused.detail.get("broken"),
        Some(&SdkValue::Bool(true)),
        "{context}: {refused:?}"
    );
    assert_eq!(
        refused.detail.get_text("cause"),
        Some(CAUSE),
        "{context}: {refused:?}"
    );
    assert!(
        refused.message.contains("uncommitted changes are lost"),
        "{context}: message must state uncommitted changes are lost: {refused:?}"
    );
    assert_eq!(
        refused.detail.get_text("fix"),
        Some(EXPECTED_FIX),
        "{context}: {refused:?}"
    );
}

#[test]
fn broken_refusals_match_contract_and_unmount_guard_allows_discard_force() {
    let (home, sent) = mounted();

    // 1. Plain unmount without --discard/--force is refused with workspace:broken
    //    and must NOT be stored as a terminal unmount guard.
    let plain_unmount = dispatch::call(
        host(&home),
        Call::Unmount {
            path: Some(MOUNT.to_owned()),
            discard: Some(false),
            force: None,
        },
    )
    .expect_err("plain unmount of broken Workspace must be refused");
    let plain_with_fix = send::unmount_fix(plain_unmount, "s1:agent", false, false);
    assert_broken_refusal_with_fix(&plain_with_fix, "plain unmount");

    // 2. Commit reaches the daemon (not blocked by unmount_guard) and gets the same refusal.
    let commit_err = dispatch::call(
        host(&home),
        Call::Commit {
            path: Some(MOUNT.to_owned()),
            force: None,
            expected: None,
            caller: None,
            detail: false,
        },
    )
    .expect_err("Commit of broken Workspace must be refused");
    let commit_with_fix = send::broken_fix(commit_err, "s1:agent");
    assert_broken_refusal_with_fix(&commit_with_fix, "commit");

    // 3. Attach refusal maps identically to Failed + workspace:broken + fix.
    let attach_failure = OperationFailure {
        request: Request::Attach(token()),
        cause: OperationCause::Remote(broken_refusal()),
    };
    let attach_refused = daemon_refusal(&attach_failure).expect("remote broken refusal");
    let attach_with_fix = send::broken_fix(attach_refused, "s1:agent");
    assert_broken_refusal_with_fix(&attach_with_fix, "attach");

    // 4. Subsequent --discard --force reaches the daemon (not blocked by unmount_guard) and succeeds.
    let forced = dispatch::call(
        host(&home),
        Call::Unmount {
            path: Some(MOUNT.to_owned()),
            discard: Some(true),
            force: Some(true),
        },
    );
    assert!(
        forced.is_ok(),
        "--discard --force after workspace:broken refusal must succeed: {forced:?}"
    );
    assert_eq!(*sent.lock().unwrap(), ["unmount", "commit", "force"]);

    SANDBOXES
        .lock()
        .unwrap()
        .retain(|(directory, _), _| !directory.starts_with(&home));
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn broken_status_and_activity_projections_agree_across_activities_without_mount_stopped() {
    for activity in [
        Activity::Idle,
        Activity::Attaching,
        Activity::Committing,
        Activity::Closing,
        Activity::LocalFailure,
        Activity::Uncertain,
    ] {
        let raw = values::status(&broken_status(activity), None);
        assert_eq!(
            raw.get("broken"),
            Some(&SdkValue::Bool(true)),
            "{activity:?}"
        );
        assert_eq!(raw.get_text("brokenCause"), Some(CAUSE), "{activity:?}");
        assert_eq!(
            raw.get("mountStopped"),
            None,
            "mountStopped must not be emitted: {activity:?}"
        );

        let projected = answers::status(&raw, "s1:agent");
        assert_eq!(projected.get_text("state"), Some("broken"), "{activity:?}");
        assert_eq!(projected.get_text("reason"), Some("failed"), "{activity:?}");
        assert_eq!(
            projected.get_text("fix"),
            Some(EXPECTED_FIX),
            "{activity:?}"
        );
    }

    for word in [
        "idle",
        "attaching",
        "committing",
        "closing",
        "local_failure",
        "failed",
        "uncertain",
    ] {
        assert_eq!(
            sandbox_state::activity(word, true, "s1:agent"),
            State::broken(Reason::Failed, Some(EXPECTED_FIX)),
            "{word}"
        );
    }
}
