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
