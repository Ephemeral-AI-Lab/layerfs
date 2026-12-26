//! #538: a terminal call over a crashed attempt or a reachable daemon
//! restart ends in the detached terminal, never in the forceable prior it
//! replaced; a lost answer before the teardown restores that prior.
//!
//! Nothing runs: a stand-in daemon answers Hello and Status, records what it
//! was sent, and drops the connection on a ForceUnmount when the scenario
//! asks for a lost answer.
//!
//! The stand-in's Status also stands for a mount a failed kernel request
//! stopped (#1426): `workspace.status` reads that mount as broken.
use layerfs_content::ObjectId;
use layerfs_history::{
    BranchId, BranchRecord, BranchSnapshot, CommitId, HistoryName, LayerId, LayerStackId,
    WorkspaceId,
};
use layerfs_home::{disk::paths, secret::keys};
use layerfs_protocol::daemon::{
    Activity, Answer, Call as ControlCall, ControlCode, ControlRefusal, DaemonPhase, DaemonStatus,
    MountPhase, MountReceipt, MountStatus, MountWork, ReadyMount, Reply, Request, WorkspaceStatus,
    WorkspaceToken,
};
use layerfs_protocol::duplex;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::lifecycle::registry::{SandboxState, SANDBOXES};
use layerfs_sandbox::record::unmount_guard::{begin_at, forceable, retryable};
use layerfs_sandbox::record::WorkspaceRecord;
use layerfs_sandbox::route::daemon::channel::pool::{Controls, Dial};
use layerfs_sandbox::route::machine::{Call, Host, Message};
use layerfs_store::data::project::record::discovery as records;
use layerfs_workspace::machine::serve;
use layerfs_workspace::machine::values;
use layerfs_workspace::{answers, route::dispatch};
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

/// What the stand-in answers a Status probe with, and what it does with a
/// ForceUnmount.
#[derive(Clone, Copy, Default)]
struct Mode {
    missing: bool,
    unattached: bool,
    /// Answer Status with a mount that stopped on a retained kernel request.
    stopped: bool,
    /// Flip Status to Missing, then drop the connection without answering:
    /// the daemon completed the force but its answer was lost.
    process_then_drop: bool,
    retire_failure: bool,
    /// Drop the connection without processing the request: nothing was
    /// teardown'd, so only the prior record may come back.
    drop: bool,
}

fn token() -> WorkspaceToken {
    WorkspaceToken {
        workspace: WorkspaceId::from_authority([3; 32]).unwrap(),
        namespace: 7,
    }
}

fn receipt() -> MountReceipt {
    MountReceipt {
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
    }
}

fn status(kernel: Option<MountStatus>) -> WorkspaceStatus {
    let root = ObjectId::for_bytes(b"unmount crash root");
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
        local_failure: Some(refused(ControlCode::Failed, "observe")),
        kernel,
    }
}

fn ready() -> MountStatus {
    MountStatus {
        phase: MountPhase::Ready,
        ready: Some(ReadyMount {
            token: token(),
            directory: MOUNT.to_owned(),
            receipt: receipt(),
        }),
        detached: false,
        work: None,
    }
}

fn unattached() -> MountStatus {
    MountStatus {
        phase: MountPhase::Unattached,
        ready: None,
        detached: false,
        work: None,
    }
}

/// A mount a failed kernel request stopped: still `Ready` on the wire, it
/// retains that request and refuses every later one.
fn stopped() -> MountStatus {
    MountStatus {
        phase: MountPhase::Ready,
        ready: ready().ready,
        detached: false,
        work: Some(MountWork {
            retained: 1,
            ..Default::default()
        }),
    }
}

fn refused(code: ControlCode, phase: &str) -> ControlRefusal {
    ControlRefusal {
        code,
        phase: phase.to_owned(),
        moved: None,
        published: None,
        detail: format!("stand-in refusal at {phase}"),
    }
}

/// One connection, until the far side closes it (bounded by its read wait).
fn serve(stream: TcpStream, mode: Arc<Mutex<Mode>>, seen: Sent) {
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
            Request::Status(_) => {
                let state = *mode.lock().unwrap();
                if state.missing {
                    Reply::Refused(refused(ControlCode::Missing, "status:probe"))
                } else if state.stopped {
                    Reply::Status(Box::new(status(Some(stopped()))))
                } else if state.unattached {
                    Reply::Status(Box::new(status(Some(unattached()))))
                } else {
                    Reply::Status(Box::new(status(Some(ready()))))
                }
            }
            // the changed-path read that follows a `workspace.status`
            Request::Sdk(call) if call.method == "backend.daemon.workspace.list_changed" => {
                Reply::Sdk(SdkValue::map([
                    ("entries", SdkValue::List(Vec::new())),
                    ("partial", SdkValue::Bool(false)),
                    ("next", SdkValue::Null),
                ]))
            }
            Request::ForceUnmount { .. } => {
                note("force");
                let state = *mode.lock().unwrap();
                if state.process_then_drop {
                    mode.lock().unwrap().missing = true;
                    return;
                }
                if state.retire_failure {
                    mode.lock().unwrap().missing = true;
                    Reply::Refused(refused(ControlCode::Unknown, "force:detached"))
                } else if state.drop {
                    return;
                } else {
                    Reply::Refused(refused(ControlCode::Invalid, "force:admission"))
                }
            }
            Request::Unmount(_) => {
                note("unmount");
                Reply::Refused(refused(ControlCode::Invalid, "unmount:admission"))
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

/// A home whose Sandbox `s1` has one recorded Workspace, live in this
/// process against a stand-in daemon.
fn mounted(label: &str) -> (PathBuf, Sent, Arc<Mutex<Mode>>, PathBuf) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    let sent: Sent = Arc::default();
    let mode: Arc<Mutex<Mode>> = Arc::default();
    let seen = sent.clone();
    let shared = mode.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let seen = seen.clone();
            let shared = shared.clone();
            std::thread::spawn(move || serve(stream, shared, seen));
        }
    });
    let home = std::env::temp_dir().join(format!("lfs-unmcrash-{label}-{}", std::process::id()));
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
    let record = record_path(&home);
    (home, sent, mode, record)
}

fn record_path(home: &Path) -> PathBuf {
    let directory = paths::sandbox_dir(home, "s1");
    let id = layerfs_protocol::sdk::hex(&token().workspace.to_bytes());
    directory.join("workspace").join(format!("{id}.unmount"))
}

fn json_path(home: &Path) -> PathBuf {
    record_path(home).with_extension("json")
}

/// A record a force may replace: the daemon answered `Retained` at `Detach`
/// with its export still held.
fn prior() -> SdkValue {
    SdkValue::map([
        ("v", SdkValue::Int(1)),
        ("state", SdkValue::text("Retained")),
        ("startedMs", SdkValue::Int(7)),
        ("path", SdkValue::text(MOUNT)),
        ("forced", SdkValue::Bool(false)),
        ("stage", SdkValue::text("Detach")),
        ("code", SdkValue::text("Failed")),
        ("message", SdkValue::text("detach not established")),
        (
            "detail",
            SdkValue::map([
                ("stage", SdkValue::text("Detach")),
                ("detached", SdkValue::Bool(false)),
            ]),
        ),
    ])
}

fn seed_prior(home: &Path) -> PathBuf {
    let record = record_path(home);
    records::save(&record, prior()).unwrap();
    record
}

/// The crash: the attempt published its `Unmounting` record and the process
/// ended before `finish`; the lease is released with the `Attempt`.
fn seed_crash(home: &Path) -> PathBuf {
    let record = record_path(home);
    let attempt = begin_at(record.clone(), MOUNT, true).unwrap();
    assert_eq!(
        records::load(&record).unwrap().get_text("state"),
        Some("Unmounting")
    );
    drop(attempt);
    assert_eq!(
        records::load(&record).unwrap().get_text("state"),
        Some("Unmounting")
    );
    record
}

fn terminal(record: &Path) -> SdkValue {
    let value = records::load(record).unwrap();
    assert_eq!(value.get_text("state"), Some("Unmounted"), "{value:?}");
    assert_eq!(
        value
            .get("detail")
            .map(|detail| detail.get_bool("detached")),
        Some(true),
        "{value:?}"
    );
    assert!(!forceable(&value), "{value:?}");
    assert!(!retryable(&value), "{value:?}");
    value
}

fn unmount(home: &Path, force: bool) -> Result<SdkValue, SdkRefusal> {
    dispatch::call(
        host(home),
        Call::Unmount {
            path: Some(MOUNT.to_owned()),
            discard: Some(true),
            force: Some(force),
        },
    )
}

fn cleanup(home: &Path) {
    SANDBOXES
        .lock()
        .unwrap()
        .retain(|(directory, _), _| !directory.starts_with(home));
    std::fs::remove_dir_all(home).unwrap();
}

/// A crash after the daemon completed the force (the machine died before
/// `finish`): the next call's refresh returns `Missing`, and the machine
/// writes the detached terminal instead of restoring the forceable prior.
/// It never sends an Unmount or ForceUnmount.
#[test]
fn crashed_after_success_restores_terminal_not_prior() {
    let (home, sent, mode, record) = mounted("success");
    seed_crash(&home);
    mode.lock().unwrap().missing = true;
    let answer = unmount(&home, true);
    assert!(answer.is_ok(), "{answer:?}");
    let kept = terminal(&record);
    assert_ne!(kept.get_text("stage"), Some("Detach"), "{kept:?}");
    assert!(!json_path(&home).exists(), "the .json witness is removed");
    assert_eq!(
        *sent.lock().unwrap(),
        Vec::<&str>::new(),
        "no terminal request is sent"
    );
    cleanup(&home);
}

/// The same crash through [`serve::unmount`] itself: the machine unmount is
/// where the terminal is written, after the refresh and before `begin`.
#[test]
fn crashed_after_success() {
    let (home, sent, mode, record) = mounted("serve");
    seed_crash(&home);
    mode.lock().unwrap().missing = true;
    let answer = serve::unmount(&host(&home), Some(MOUNT), true, true);
    assert!(answer.is_ok(), "{answer:?}");
    terminal(&record);
    assert!(!json_path(&home).exists(), "the .json witness is removed");
    assert_eq!(
        *sent.lock().unwrap(),
        Vec::<&str>::new(),
        "no terminal request is sent"
    );
    cleanup(&home);
}

/// A forced attempt that left the seeded `Unmounting` record behind: the
/// daemon completed the force and dropped the connection (`Receive` ->
/// `Unavailable`), so the next refresh is `Missing` and the terminal is
/// written. The not-completed control (the connection drops before the
/// request is processed) keeps the forceable prior: no daemon answer and the
/// entry still present restore it.
#[test]
fn crash_mid_force_daemon_completed_writes_terminal() {
    // Completed: the daemon is gone from the record's point of view.
    let (home, _, mode, record) = mounted("mid-complete");
    seed_crash(&home);
    mode.lock().unwrap().missing = true;
    mode.lock().unwrap().process_then_drop = true;
    let answer = unmount(&home, true);
    assert!(answer.is_ok(), "{answer:?}");
    terminal(&record);
    assert!(!json_path(&home).exists(), "the .json witness is removed");
    cleanup(&home);

    // Not completed: no answer, the entry is still present, so the prior
    // record (with its forceable facts) is restored, not terminalized.
    let (home, sent, mode, record) = mounted("mid-restore");
    seed_prior(&home);
    mode.lock().unwrap().drop = true;
    let answer = unmount(&home, true);
    let refusal = answer.expect_err("the lost answer is reported");
    assert_eq!(refusal.code, "Unavailable", "{refusal:?}");
    let kept = records::load(&record).unwrap();
    assert_eq!(kept.get_text("state"), Some("Retained"), "{kept:?}");
    assert!(
        forceable(&kept),
        "the pre-depart prior is restored: {kept:?}"
    );
    assert_eq!(*sent.lock().unwrap(), ["force"], "the force was attempted");
    cleanup(&home);
}

#[test]
fn owner_failure_after_departure_reports_failure_and_clears_mount() {
    let (home, sent, mode, record) = mounted("retire-failure");
    mode.lock().unwrap().retire_failure = true;
    let failure = unmount(&home, true).expect_err("owner failure must reach the caller");
    assert_eq!(failure.detail.get_text("phase"), Some("force:detached"));
    terminal(&record);
    assert!(!json_path(&home).exists());
    assert!(unmount(&home, true).is_ok());
    assert_eq!(
        *sent.lock().unwrap(),
        ["force"],
        "a terminal mount is not dialed again"
    );
    cleanup(&home);
}

/// #1426: a mount that stopped on a retained kernel request has a daemon
/// whose activity still reads `Idle`, while every later kernel request is
/// refused. Its status is broken `failed` with no fix: retained request
/// custody is not forceable. A serving mount reads as before.
#[test]
fn a_stopped_mount_is_broken_failed_with_no_fix() {
    let broken = |answer: &SdkValue| {
        assert_eq!(answer.get_text("state"), Some("broken"), "{answer:?}");
        assert_eq!(answer.get_text("reason"), Some("failed"));
        assert_eq!(answer.get("fix"), Some(&SdkValue::Null));
        assert_eq!(answer.get("op"), Some(&SdkValue::Null));
        assert_eq!(answer.get_text("activity"), Some("idle"));
    };
    let stopped = values::status(&status(Some(stopped())), None);
    assert_eq!(stopped.get("mountStopped"), Some(&SdkValue::Bool(true)));
    broken(&answers::status(&stopped, "s1:agent"));
    let serving = values::status(&status(Some(ready())), None);
    assert_eq!(serving.get("mountStopped"), Some(&SdkValue::Bool(false)));
    assert_eq!(
        answers::status(&serving, "s1:agent").get_text("state"),
        Some("ready")
    );

    // An NFS export (`abi_major == 0`) keeps serving when `work.retained > 0`:
    // it is never read as a stopped mount, and `LocalFailure` keeps its fix.
    let mut nfs_ready = ready();
    if let Some(ready) = nfs_ready.ready.as_mut() {
        ready.receipt.abi_major = 0;
        ready.receipt.abi_minor = 0;
    }
    nfs_ready.work = Some(MountWork {
        retained: 1,
        ..Default::default()
    });
    let nfs_idle = values::status(&status(Some(nfs_ready.clone())), None);
    assert_eq!(nfs_idle.get("mountStopped"), Some(&SdkValue::Bool(false)));
    assert_eq!(
        answers::status(&nfs_idle, "s1:agent").get_text("state"),
        Some("ready")
    );
    let mut nfs_failed_status = status(Some(nfs_ready));
    nfs_failed_status.activity = Activity::LocalFailure;
    let nfs_failed = answers::status(&values::status(&nfs_failed_status, None), "s1:agent");
    assert_eq!(nfs_failed.get_text("state"), Some("broken"));
    assert_eq!(
        nfs_failed.get_text("fix"),
        Some("layerfs workspace unmount s1:agent --force")
    );

    // The same read over the daemon's wire answer.
    let (home, _, mode, _) = mounted("stopped");
    let over = || {
        serve::status_with(
            &host(&home),
            (Some(MOUNT), serve::Listing::default()),
            &mut |_, _| None,
        )
    };
    mode.lock().unwrap().stopped = true;
    broken(&answers::status(&over().unwrap(), "s1:agent"));
    mode.lock().unwrap().stopped = false;
    assert_eq!(
        answers::status(&over().unwrap(), "s1:agent").get_text("state"),
        Some("ready")
    );
    cleanup(&home);
}
