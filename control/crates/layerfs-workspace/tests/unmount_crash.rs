//! #538: a terminal call over a crashed attempt or a reachable daemon
//! restart ends in the detached terminal, never in the forceable prior it
//! replaced; a lost answer before the teardown restores that prior.
//!
//! Nothing runs: a stand-in daemon answers Hello and Status, records what it
//! was sent, and drops the connection on a DetachRevoked when the scenario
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
    MountReceipt, MountStatus, ReadyMount, Reply, Request, WorkspaceStatus, WorkspaceToken,
};
use layerfs_protocol::duplex;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::lifecycle::registry::{SandboxState, SANDBOXES};
use layerfs_sandbox::record::unmount_guard::{begin_inner, forceable, retryable};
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
/// DetachRevoked.
#[derive(Clone, Default)]
struct Mode {
    on_status: Option<Arc<dyn Fn() + Send + Sync>>,
    complete: bool,
    clean_close: bool,
    staged: bool,
    retry_detach: bool,
    pending_release: bool,
    retained_export: bool,
    drop_refusal: bool,
    refuse_revoke: bool,
    lose_revoke: bool,
    recovery: bool,
    full: bool,
    still_mounted: bool,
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
        route: layerfs_protocol::provision::daemon_setup::KernelRoute::Fuse,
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
        published: None,
        local: None, // the engine refused the observation
        broken: None,
        kernel,
    }
}

/// The Status of a Workspace whose mount stopped: its daemon says it is
/// broken, with the request's cause.
fn broken_status() -> WorkspaceStatus {
    WorkspaceStatus {
        broken: Some("a kernel request failed".to_owned()),
        ..status(Some(stopped()))
    }
}

fn ready() -> MountStatus {
    MountStatus {
        mounted: true,
        ready: Some(ReadyMount {
            token: token(),
            directory: MOUNT.to_owned(),
            receipt: receipt(),
        }),
        detached: false,
    }
}

fn unattached() -> MountStatus {
    MountStatus {
        mounted: false,
        ready: None,
        detached: false,
    }
}

/// A mount a failed kernel request stopped: still `Ready` on the wire, it
/// retains that request and refuses every later one.
fn stopped() -> MountStatus {
    MountStatus {
        mounted: true,
        ready: ready().ready,
        detached: false,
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
    if mode.lock().unwrap().full {
        use duplex::admission::{self, AdmissionNotice, AdmissionReason};
        use std::io::Read;
        let mut stream = stream;
        let full = AdmissionNotice::new(AdmissionReason::NoPoolSlot, 0, 0, 0);
        let _ = admission::write(&mut stream, &full);
        let _ = stream.read(&mut [0; 512]);
        return;
    }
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
                phase: if mode.lock().unwrap().recovery {
                    DaemonPhase::Recovery
                } else {
                    DaemonPhase::ControlReady
                },
                store_session: layerfs_protocol::daemon::StoreSession::Open,
                build: layerfs_protocol::daemon::DaemonBuild {
                    stamp: "unknown".to_owned(),
                    sha256: [0; 32],
                },
            }),
            Request::Status(_) => {
                if mode.lock().unwrap().recovery {
                    note("status");
                }
                let state = mode.lock().unwrap().clone();
                if let Some(on_status) = state.on_status {
                    on_status();
                }
                if state.missing {
                    Reply::Refused(refused(ControlCode::Missing, "status:probe"))
                } else if state.pending_release {
                    let mut pending = status(Some(unattached()));
                    pending.broken = Some(layerfs_protocol::daemon::RELEASE_PENDING.to_owned());
                    Reply::Status(Box::new(pending))
                } else if state.staged || state.retry_detach {
                    let mut staged = status(Some(ready()));
                    staged.activity = if state.retained_export {
                        Activity::Uncertain
                    } else {
                        Activity::Closing
                    };
                    staged.broken = Some(
                        if state.retry_detach {
                            layerfs_protocol::daemon::DETACH_RETRYABLE
                        } else {
                            layerfs_protocol::daemon::REVOKED_BEFORE_DETACH
                        }
                        .to_owned(),
                    );
                    Reply::Status(Box::new(staged))
                } else if state.stopped {
                    Reply::Status(Box::new(broken_status()))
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
                    ("activity", SdkValue::text("Committing")),
                    ("pendingMerge", SdkValue::Bool(true)),
                    ("partial", SdkValue::Bool(false)),
                    ("next", SdkValue::Null),
                ]))
            }
            Request::RevokeForUnmount(target) => {
                assert_eq!(target, token());
                note("revoke");
                let state = mode.lock().unwrap().clone();
                if state.lose_revoke {
                    return;
                }
                if state.refuse_revoke {
                    Reply::Refused(refused(ControlCode::Invalid, "force:admission"))
                } else {
                    Reply::Revoked(target, 17)
                }
            }
            Request::ResumeRelease(target) => {
                assert_eq!(target, token());
                note("release");
                Reply::UnmountPending(target, layerfs_protocol::daemon::CommitKnowledge::Unknown)
            }
            Request::DetachRevoked(_, 17) => {
                note("force");
                let state = mode.lock().unwrap().clone();
                if state.clean_close {
                    mode.lock().unwrap().missing = true;
                    Reply::Unmounted(token(), layerfs_protocol::daemon::CommitKnowledge::Absent)
                } else if state.complete {
                    mode.lock().unwrap().missing = true;
                    Reply::UnmountPending(
                        token(),
                        layerfs_protocol::daemon::CommitKnowledge::Unknown,
                    )
                } else if state.drop_refusal {
                    return;
                } else if state.process_then_drop {
                    if state.recovery {
                        mode.lock().unwrap().full = true;
                    }
                    mode.lock().unwrap().missing = true;
                    return;
                } else if state.still_mounted {
                    Reply::Refused(refused(ControlCode::Failed, "unmount:still_mounted"))
                } else if state.retire_failure {
                    mode.lock().unwrap().missing = true;
                    Reply::Refused(refused(ControlCode::Unknown, "force:detached"))
                } else if state.drop {
                    return;
                } else {
                    Reply::Refused(refused(ControlCode::Invalid, "force:admission"))
                }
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
        reach_hint: None,
        others: Vec::new(),
    }
}

/// A home whose Sandbox `s1` has one recorded Workspace, live in this
/// process against a stand-in daemon.
fn mounted(label: &str) -> (PathBuf, Sent, Arc<Mutex<Mode>>, PathBuf) {
    mounted_with_capacity(label, 4)
}

fn mounted_with_capacity(
    label: &str,
    workspaces: u32,
) -> (PathBuf, Sent, Arc<Mutex<Mode>>, PathBuf) {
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
            ("layout", SdkValue::Int(5)),
            ("name", text("s1")),
            (
                "daemons",
                SdkValue::List(vec![SdkValue::map([
                    ("store", text("shop")),
                    ("workspaces", SdkValue::Int(workspaces.into())),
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
        workspaces,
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
    let attempt = begin_inner(record.clone(), MOUNT, true, None).unwrap();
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

fn unmount(home: &Path) -> Result<SdkValue, SdkRefusal> {
    dispatch::call(
        host(home),
        Call::Unmount {
            path: Some(MOUNT.to_owned()),
        },
    )
}

#[test]
fn lost_force_and_lost_probe_still_require_inspection() {
    let (home, sent, mode, record) = mounted("lost-both");
    let cmd = command(&home);
    *mode.lock().unwrap() = Mode {
        recovery: true,
        process_then_drop: true,
        ..Default::default()
    };
    assert!(unmount(&home).is_err());
    let witness = records::load(&record).unwrap();
    assert_eq!(witness.get_text("state"), Some("Unmounting"));
    *mode.lock().unwrap() = Mode {
        recovery: true,
        missing: true,
        ..Default::default()
    };
    let second = unmount(&home);
    let calls = sent.lock().unwrap().clone();
    let cancelled = layerfs_sandbox::record::exec::read(&cmd)
        .unwrap()
        .is_none_or(|e| e.cancel.is_some());
    assert_eq!(calls, ["revoke", "force", "status"]);
    assert!(second.is_ok(), "{second:?}");
    assert!(cancelled);
    terminal(&record);
    cleanup(&home);
}

fn command(home: &Path) -> PathBuf {
    use layerfs_sandbox::exec::id::ExecId;
    use layerfs_sandbox::record::exec;
    let id = ExecId::parse("held").unwrap();
    let ws = layerfs_protocol::sdk::hex(&token().workspace.to_bytes());
    let path = exec::file(&paths::sandbox_dir(home, "s1"), &ws, id.as_str());
    private(path.parent().unwrap());
    let entry = exec::ExecRecord::new(&id, &ws, (MOUNT, None));
    layerfs_home::disk::write_entity(&path, &entry.encode()).unwrap();
    path
}

#[test]
fn failed_publication_still_settles_an_attempted_detach_without_removing_the_mount_record() {
    use layerfs_sandbox::record::{exec, unmount_guard};
    let (home, _, _, record) = mounted("failed-publication");
    let state = layerfs_sandbox::lifecycle::registry::sandbox(&host(&home)).unwrap();
    let command = command(&home);
    let mut owner = unmount_guard::begin(&state, token(), MOUNT).unwrap();
    unmount_guard::detaching(&mut owner).unwrap();
    std::fs::remove_file(&record).unwrap();
    std::fs::create_dir(&record).unwrap();
    let answer = unmount_guard::conclude(
        &state,
        token(),
        std::time::Instant::now() + std::time::Duration::from_secs(5),
        &owner,
        MOUNT,
        Ok(values::unmounted(&layerfs_sandbox::Unmounted::Closed)),
        false,
    )
    .unwrap();
    assert_eq!(answer.get_text("kind"), Some("Unmounted"));
    assert!(answer.get_text("cleanupError").is_some());
    assert!(exec::read(&command).unwrap().unwrap().cancel.is_some());
    assert!(json_path(&home).exists());
    drop(owner);
    cleanup(&home);
}

#[test]
fn an_occupied_recovery_slot_leaves_commands_and_mount_unchanged() {
    let (home, sent, mode, record) = mounted("full");
    let command = command(&home);
    let prior = std::fs::read(&command).unwrap();
    mode.lock().unwrap().full = true;
    let refusal = unmount(&home).unwrap_err();
    assert_eq!(refusal.code, "Capacity", "{refusal:?}");
    assert_eq!(std::fs::read(command).unwrap(), prior);
    assert!(sent.lock().unwrap().is_empty());
    assert!(!record.exists());
    assert!(json_path(&home).exists());
    cleanup(&home);
}

#[test]
fn force_reaches_recovery_with_every_local_lease_busy() {
    let (home, sent, mode, record) = mounted("reserved");
    let state = layerfs_sandbox::lifecycle::registry::sandbox(&host(&home)).unwrap();
    let _leases: Vec<_> = (0..layerfs_sandbox::route::daemon::channel::pool::CONNECTIONS)
        .map(|_| state.controls.lend().unwrap())
        .collect();
    let command = command(&home);
    let prior = std::fs::read(&command).unwrap();
    mode.lock().unwrap().recovery = true;
    mode.lock().unwrap().refuse_revoke = true;
    let refusal = unmount(&home).unwrap_err();
    assert_eq!(refusal.detail.get_text("phase"), Some("force:admission"));
    assert_eq!(*sent.lock().unwrap(), ["revoke"]);
    assert_eq!(std::fs::read(command).unwrap(), prior);
    assert!(!record.exists());
    assert!(json_path(&home).exists());
    cleanup(&home);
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
/// It never sends another revocation or detach.
#[test]
fn crashed_after_success_restores_terminal_not_prior() {
    let (home, sent, mode, record) = mounted("success");
    let command = command(&home);
    seed_crash(&home);
    mode.lock().unwrap().missing = true;
    let answer = unmount(&home);
    assert!(answer.is_ok(), "{answer:?}");
    let kept = terminal(&record);
    assert!(
        !command.exists(),
        "command records are reclaimed on restart"
    );
    assert_ne!(kept.get_text("stage"), Some("Detach"), "{kept:?}");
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
/// written. A still-present mount cannot prove the original force stopped.
#[test]
fn crash_mid_force_daemon_completed_writes_terminal() {
    // Completed: the daemon is gone from the record's point of view.
    let (home, _, mode, record) = mounted("mid-complete");
    seed_crash(&home);
    mode.lock().unwrap().missing = true;
    mode.lock().unwrap().process_then_drop = true;
    let answer = unmount(&home);
    assert!(answer.is_ok(), "{answer:?}");
    terminal(&record);
    assert!(!json_path(&home).exists(), "the .json witness is removed");
    cleanup(&home);

    // A dropped request and one still awaiting dispatch are indistinguishable.
    let (home, sent, mode, record) = mounted("mid-restore");
    seed_prior(&home);
    mode.lock().unwrap().drop = true;
    let answer = unmount(&home);
    let refusal = answer.expect_err("the lost answer is reported");
    assert_eq!(refusal.code, "Unavailable", "{refusal:?}");
    let kept = records::load(&record).unwrap();
    assert_eq!(kept.get_text("state"), Some("Unmounting"));
    assert!(!forceable(&kept));
    assert_eq!(unmount(&home).unwrap_err().code, "Unknown");
    assert_eq!(*sent.lock().unwrap(), ["revoke", "force"]);
    mode.lock().unwrap().missing = true;
    unmount(&home).unwrap();
    terminal(&record);
    assert_eq!(*sent.lock().unwrap(), ["revoke", "force"]);
    cleanup(&home);
}

#[test]
fn owner_failure_after_departure_reports_failure_and_clears_mount() {
    let (home, sent, mode, record) = mounted("retire-failure");
    mode.lock().unwrap().retire_failure = true;
    let failure = unmount(&home).expect_err("owner failure must reach the caller");
    assert_eq!(failure.detail.get_text("phase"), Some("force:detached"));
    terminal(&record);
    assert!(!json_path(&home).exists());
    assert!(unmount(&home).is_ok());
    assert_eq!(
        *sent.lock().unwrap(),
        ["revoke", "force"],
        "a terminal mount is not dialed again"
    );
    cleanup(&home);
}

/// #1426, #469: a mount that stopped on a retained kernel request has a
/// daemon whose activity still reads `Idle`, while every later kernel request
/// is refused; the daemon says the Workspace is broken. Its status is broken
/// `failed`, fixed by a discarding, forced unmount. A serving mount reads as
/// before.
#[test]
fn a_stopped_mount_is_broken_failed_with_the_discarding_force_fix() {
    let broken = |answer: &SdkValue| {
        assert_eq!(answer.get_text("state"), Some("broken"), "{answer:?}");
        assert_eq!(answer.get_text("reason"), Some("failed"));
        assert_eq!(
            answer.get_text("fix"),
            Some("layerfs workspace unmount s1:agent")
        );
        assert_eq!(answer.get("op"), Some(&SdkValue::Null));
        assert_eq!(answer.get_text("activity"), Some("idle"));
    };
    let stopped = values::status(&broken_status(), None);
    assert_eq!(stopped.get("broken"), Some(&SdkValue::Bool(true)));
    assert_eq!(
        stopped.get_text("brokenCause"),
        Some("a kernel request failed")
    );
    broken(&answers::status(&stopped, "s1:agent"));
    let serving = values::status(&status(Some(ready())), None);
    assert_eq!(serving.get("broken"), Some(&SdkValue::Bool(false)));
    assert_eq!(
        answers::status(&serving, "s1:agent").get_text("state"),
        Some("ready")
    );

    // An NFS export (the `Nfs` route) keeps serving after attachment:
    // it is never read as a stopped mount, and `LocalFailure` keeps its fix.
    let mut nfs_ready = ready();
    if let Some(ready) = nfs_ready.ready.as_mut() {
        ready.receipt.route = layerfs_protocol::provision::daemon_setup::KernelRoute::Nfs;
        ready.receipt.abi_minor = 0;
    }
    let nfs_idle = values::status(&status(Some(nfs_ready.clone())), None);
    assert_eq!(nfs_idle.get("broken"), Some(&SdkValue::Bool(false)));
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
        Some("layerfs workspace unmount s1:agent")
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
    // The changed-path read saw a Commit start after the Idle snapshot.
    // Its pending base still applies, but its phase must not leak into Idle.
    let answer = answers::status(&over().unwrap(), "s1:agent");
    assert_eq!(answer.get_text("state"), Some("ready"));
    assert!(answer.get_bool("pending_merge"));
    assert_eq!(answer.get("op"), Some(&SdkValue::Null));
    cleanup(&home);
}

#[test]
fn force_expires_before_sending_when_the_sandbox_turn_is_held() {
    let (home, sent, _, record) = mounted("turn-expired");
    let dir = paths::sandbox_dir(&home, "s1");
    let turn = layerfs_sandbox::record::discovery::guard(&dir).unwrap();
    let cmd = command(&home);
    let original = std::fs::read(&cmd).unwrap();
    let started = std::time::Instant::now();
    let refusal = unmount(&home).unwrap_err();
    assert_eq!(refusal.code, "Capacity", "{refusal:?}");
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(sent.lock().unwrap().is_empty());
    assert!(!record.exists());
    assert_eq!(std::fs::read(cmd).unwrap(), original);
    drop(turn);
    cleanup(&home);
}

#[test]
fn force_reply_lost_and_token_still_ready_requires_a_witness() {
    let (home, sent, mode, record) = mounted("ready-unconfirmed");
    let cmd = command(&home);
    let original = std::fs::read(&cmd).unwrap();
    *mode.lock().unwrap() = Mode {
        recovery: true,
        drop: true,
        ..Default::default()
    };
    let result = unmount(&home).unwrap_err();
    let calls = sent.lock().unwrap().clone();
    let witness = record.exists();
    let now = std::fs::read(&cmd).unwrap();
    assert!(layerfs_sandbox::record::exec::read(&cmd)
        .unwrap()
        .unwrap()
        .cancel
        .is_none());
    cleanup(&home);
    assert_eq!(calls, ["revoke", "force", "status"]);
    assert_eq!(
        original, now,
        "a lost reply alone cannot confirm a detach attempt"
    );
    assert!(witness, "Ready does not fence the lost request {result:?}");
}

#[test]
fn lost_revoke_does_not_signal_until_exact_acknowledgement() {
    let (home, sent, mode, record) = mounted("lost-revoke");
    let command = command(&home);
    let before = std::fs::read(&command).unwrap();
    mode.lock().unwrap().lose_revoke = true;
    assert!(unmount(&home).is_err());
    assert!(records::load(&record).unwrap().get_bool("revoking"));
    assert_eq!(*sent.lock().unwrap(), ["revoke"]);
    assert_eq!(std::fs::read(&command).unwrap(), before);
    *mode.lock().unwrap() = Mode {
        still_mounted: true,
        ..Default::default()
    };
    let failure = unmount(&home).unwrap_err();
    assert_eq!(
        failure.detail.get_text("phase"),
        Some("unmount:still_mounted")
    );
    assert_eq!(*sent.lock().unwrap(), ["revoke", "revoke", "force"]);
    assert!(layerfs_sandbox::record::exec::read(&command)
        .unwrap()
        .unwrap()
        .cancel
        .is_some());
    cleanup(&home);
}

#[test]
fn a_held_record_lock_reserves_time_for_detach_and_cleanup_resumes_once() {
    let (home, sent, mode, receipt) = mounted("settle-deadline");
    let cmd = command(&home);
    mode.lock().unwrap().complete = true;
    let dir = paths::sandbox_dir(&home, "s1");
    let held = layerfs_sandbox::record::lock_in(&dir, "s1").unwrap();
    let started = std::time::Instant::now();
    let answer = unmount(&home).unwrap();
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(*sent.lock().unwrap(), ["revoke", "force"]);
    assert_eq!(answer.get_text("commit"), Some("unknown"));
    assert!(answer.get_text("cleanupError").is_some());
    assert!(records::load(&receipt)
        .unwrap()
        .get_text("controlCleanup")
        .is_some());
    assert!(cmd.exists() && json_path(&home).exists());
    drop(held);
    let recovered = unmount(&home).unwrap();
    assert_eq!(recovered.get_text("commit"), Some("unknown"));
    assert_eq!(recovered.get_text("cleanup"), Some("Held"));
    assert!(recovered.get_text("cleanupError").is_none());
    assert_eq!(*sent.lock().unwrap(), ["revoke", "force"]);
    assert!(!cmd.exists() && !json_path(&home).exists());
    cleanup(&home);
}

#[test]
fn an_exact_id_repeat_returns_the_saved_receipt_if_json_vanishes_during_status() {
    let (home, sent, mode, _) = mounted("concurrent-unlink");
    let json = json_path(&home);
    let live = std::fs::read(&json).unwrap();
    let by_id = || {
        dispatch::call(
            host(&home),
            Call::Unmount {
                path: Some(layerfs_protocol::sdk::hex(&token().workspace.to_bytes())),
            },
        )
    };
    mode.lock().unwrap().complete = true;
    let first = by_id().unwrap();
    // Recreate the interval between publishing the receipt and unlinking JSON.
    std::fs::write(&json, live).unwrap();
    sent.lock().unwrap().clear();
    *mode.lock().unwrap() = Mode {
        recovery: true,
        missing: true,
        on_status: Some(Arc::new(move || std::fs::remove_file(&json).unwrap())),
        ..Default::default()
    };
    assert_eq!(by_id().unwrap(), first);
    assert_eq!(*sent.lock().unwrap(), ["status"]);
    cleanup(&home);
}

#[test]
fn an_exact_id_repeat_keeps_the_retirement_slot_during_status() {
    use layerfs_sandbox::record::unmount_guard;
    let (home, _, mode, file) = mounted_with_capacity("leased-receipt", 1);
    let by_id = || {
        dispatch::call(
            host(&home),
            Call::Unmount {
                path: Some(layerfs_protocol::sdk::hex(&token().workspace.to_bytes())),
            },
        )
    };
    mode.lock().unwrap().complete = true;
    let first = by_id().unwrap();
    assert_eq!(first.get_text("cleanup"), Some("Held"));
    let state = layerfs_sandbox::lifecycle::registry::sandbox(&host(&home)).unwrap();
    let result = Arc::new(Mutex::new(None));
    let sampled = result.clone();
    // Run admission while the exact-ID repeat is waiting for Status.
    mode.lock().unwrap().on_status = Some(Arc::new(move || {
        *sampled.lock().unwrap() = Some(unmount_guard::prune(&state));
    }));
    assert_eq!(by_id().unwrap(), first);
    assert!(file.exists());
    let prune = result.lock().unwrap().take().unwrap();
    assert_eq!(prune.unwrap_err().code, "Capacity");
    cleanup(&home);
}

#[test]
fn exact_id_repeats_pending_receipt_through_name_reuse_until_cleanup_is_proven() {
    use layerfs_sandbox::record::{unmount_guard, WorkspaceScope};
    let (home, sent, mode, file) = mounted("repeat-id");
    let state = layerfs_sandbox::lifecycle::registry::sandbox(&host(&home)).unwrap();
    let id = layerfs_protocol::sdk::hex(&token().workspace.to_bytes());
    let by_id = || {
        dispatch::call(
            host(&home),
            Call::Unmount {
                path: Some(id.clone()),
            },
        )
    };
    mode.lock().unwrap().complete = true;
    let first = by_id().unwrap();
    assert_eq!(first.get_text("cleanup"), Some("Held"));
    assert!(!json_path(&home).exists());
    assert_eq!(by_id().unwrap(), first);
    let binding = unmount_guard::subject(&state.directory, &id)
        .unwrap()
        .unwrap();
    assert!(WorkspaceScope::parse("shop/api").unwrap().holds(&binding));
    assert!(!WorkspaceScope::parse("shop/other").unwrap().holds(&binding));
    assert!(!WorkspaceScope::parse("shop/api/other")
        .unwrap()
        .holds(&binding));
    let replacement = layerfs_protocol::sdk::hex(&[9; 32]);
    let live = state
        .directory
        .join("workspace")
        .join(format!("{replacement}.json"));
    WorkspaceRecord::mounted(
        replacement,
        Some("new"),
        ("api", "shop"),
        ("agent", MOUNT),
        8,
    )
    .write(&live)
    .unwrap();
    mode.lock().unwrap().missing = false;
    mode.lock().unwrap().pending_release = true;
    unmount_guard::prune(&state).unwrap();
    assert!(file.exists());
    assert_eq!(by_id().unwrap(), first);
    assert!(live.exists());
    unmount_guard::check(&state, MOUNT).unwrap();
    assert!(unmount_guard::find_in(&state.directory, MOUNT)
        .unwrap()
        .is_none());
    mode.lock().unwrap().full = true;
    unmount_guard::prune(&state).unwrap();
    assert!(file.exists());
    *mode.lock().unwrap() = Mode {
        missing: true,
        ..Default::default()
    };
    unmount_guard::prune(&state).unwrap();
    assert!(!file.exists());
    // A delayed missing reply must not recreate the pruned generation's lock.
    unmount_guard::recover_terminal(
        &state,
        MOUNT,
        token(),
        std::time::Instant::now() + Duration::from_secs(1),
        None,
        None,
    )
    .unwrap();
    assert!(!file.with_extension("unmount-lock").exists());
    assert_eq!(by_id().unwrap_err().code, "NotMounted");
    assert!(live.exists());
    assert_eq!(*sent.lock().unwrap(), ["revoke", "force", "release"]);
    cleanup(&home);
}

#[test]
fn concurrent_unmount_joins_the_exact_owner_without_dispatch() {
    use layerfs_sandbox::record::unmount_guard;
    let (home, sent, _, _) = mounted("join");
    let state = layerfs_sandbox::lifecycle::registry::sandbox(&host(&home)).unwrap();
    let owner = unmount_guard::begin(&state, token(), MOUNT).unwrap();
    let worker = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(80));
        let answer = SdkValue::map([
            ("kind", SdkValue::text("Unmounted")),
            ("commit", SdkValue::text("unknown")),
            ("cleanup", SdkValue::text("Held")),
        ]);
        unmount_guard::finish(&owner, MOUNT, &Ok(answer), false).unwrap();
    });
    let response = unmount(&home).unwrap();
    worker.join().unwrap();
    assert_eq!(response.get_text("commit"), Some("unknown"));
    assert!(response.get_bool("cleanupPending"));
    assert!(sent.lock().unwrap().is_empty());
    cleanup(&home);
}

#[test]
fn crash_after_detach_witness_requires_an_exact_staged_status() {
    use layerfs_sandbox::record::unmount_guard;
    let (home, sent, mode, _) = mounted("staged");
    let state = layerfs_sandbox::lifecycle::registry::sandbox(&host(&home)).unwrap();
    let mut abandoned = unmount_guard::begin(&state, token(), MOUNT).unwrap();
    unmount_guard::detaching(&mut abandoned).unwrap();
    drop(abandoned);
    assert_eq!(unmount(&home).unwrap_err().code, "Unknown");
    assert!(sent.lock().unwrap().is_empty());
    *mode.lock().unwrap() = Mode {
        staged: true,
        complete: true,
        ..Default::default()
    };
    let answer = unmount(&home).unwrap();
    assert_eq!(answer.get_text("commit"), Some("unknown"));
    assert_eq!(*sent.lock().unwrap(), ["revoke", "force"]);
    cleanup(&home);
}

#[test]
fn lost_detach_reply_and_refused_release_resume_only_the_release() {
    let (home, sent, mode, _) = mounted("lost-release");
    mode.lock().unwrap().drop_refusal = true;
    assert!(unmount(&home).is_err());
    *mode.lock().unwrap() = Mode {
        pending_release: true,
        ..Default::default()
    };
    let answer = unmount(&home).unwrap();
    assert_eq!(answer.get_text("commit"), Some("unknown"));
    assert_eq!(*sent.lock().unwrap(), ["revoke", "force", "release"]);
    cleanup(&home);
}

#[test]
fn lost_detach_refusal_can_resume_from_exact_daemon_custody() {
    resume_refusal("lost-refusal", false);
}

#[test]
fn lost_nfs_refusal_keeps_uncertain_commit_and_retries_detach() {
    resume_refusal("lost-export", true);
}

fn resume_refusal(label: &str, retained_export: bool) {
    let (home, sent, mode, _) = mounted(label);
    mode.lock().unwrap().drop_refusal = true;
    assert!(unmount(&home).is_err());
    *mode.lock().unwrap() = Mode {
        retry_detach: true,
        retained_export,
        complete: true,
        ..Default::default()
    };
    let answer = unmount(&home).unwrap();
    assert_eq!(answer.get_text("commit"), Some("unknown"));
    assert_eq!(
        *sent.lock().unwrap(),
        ["revoke", "force", "revoke", "force"]
    );
    cleanup(&home);
}

#[test]
fn crash_after_receipt_before_unlink_can_resume_a_refused_release() {
    use layerfs_sandbox::record::unmount_guard;
    let (home, sent, mode, _) = mounted("before-unlink");
    let state = layerfs_sandbox::lifecycle::registry::sandbox(&host(&home)).unwrap();
    let owner = unmount_guard::begin(&state, token(), MOUNT).unwrap();
    let answer = SdkValue::map([
        ("kind", SdkValue::text("Unmounted")),
        ("commit", SdkValue::text("unknown")),
        ("cleanup", SdkValue::text("Held")),
    ]);
    unmount_guard::finish(&owner, MOUNT, &Ok(answer.clone()), false).unwrap();
    drop(owner);
    assert!(json_path(&home).exists());
    mode.lock().unwrap().pending_release = true;
    let id = layerfs_protocol::sdk::hex(&token().workspace.to_bytes());
    assert_eq!(
        dispatch::call(host(&home), Call::Unmount { path: Some(id) }).unwrap(),
        answer
    );
    assert_eq!(*sent.lock().unwrap(), ["release"]);
    assert!(!json_path(&home).exists());
    cleanup(&home);
}

#[test]
fn crash_after_json_unlink_leaves_a_reclaimable_receipt() {
    use layerfs_sandbox::record::unmount_guard;
    let (home, sent, _, file) = mounted("after-unlink");
    let state = layerfs_sandbox::lifecycle::registry::sandbox(&host(&home)).unwrap();
    let owner = unmount_guard::begin(&state, token(), MOUNT).unwrap();
    let answer = SdkValue::map([
        ("kind", SdkValue::text("Unmounted")),
        ("commit", SdkValue::text("unknown")),
    ]);
    unmount_guard::finish(&owner, MOUNT, &Ok(answer.clone()), false).unwrap();
    unmount_guard::cleanup(
        &state,
        token(),
        std::time::Instant::now() + Duration::from_secs(1),
    )
    .unwrap();
    // Simulate the crash by dropping the owner without calling settled().
    drop(owner);
    assert!(!json_path(&home).exists());
    let receipt = records::load(&file).unwrap();
    assert_eq!(receipt.get("controlCleanup"), Some(&SdkValue::Bool(false)));
    assert_eq!(unmount_guard::repeat(&receipt).unwrap(), answer);
    unmount_guard::prune(&state).unwrap();
    assert!(!file.exists());
    assert!(!file.with_extension("unmount-lock").exists());
    assert!(sent.lock().unwrap().is_empty());
    cleanup(&home);
}

#[test]
fn stale_probe_cannot_resume_a_deleted_attempt() {
    stale_probe("lost-deleted", true, false, Change::Delete);
}

#[test]
fn stale_probe_cannot_resume_a_replaced_attempt() {
    stale_probe("lost-replaced", true, false, Change::Replace);
}

#[test]
fn stale_probe_cannot_revoke_over_a_replaced_attempt() {
    stale_probe("staged-replaced", false, false, Change::Replace);
}

#[test]
fn stale_probe_cannot_resume_a_deleted_terminal_receipt() {
    stale_probe("terminal-deleted", true, true, Change::Delete);
}

#[test]
fn stale_probe_cannot_resume_after_daemon_replacement() {
    stale_probe("daemon-replaced", true, true, Change::Daemon);
}

#[test]
fn stale_probe_cannot_resume_after_token_replacement() {
    stale_probe("token-replaced", true, true, Change::Token);
}

#[test]
fn stale_probe_joins_a_competing_lease_within_the_original_budget() {
    stale_probe("lease-taken", true, true, Change::Lease);
}

#[derive(Clone, Copy)]
enum Change {
    Delete,
    Replace,
    Daemon,
    Token,
    Lease,
}

fn stale_probe(label: &str, pending_release: bool, completed: bool, change: Change) {
    use layerfs_sandbox::record::{discovery, unmount_guard};
    let (home, sent, mode, file) = mounted(label);
    let state = layerfs_sandbox::lifecycle::registry::sandbox(&host(&home)).unwrap();
    let mut owner = unmount_guard::begin(&state, token(), MOUNT).unwrap();
    unmount_guard::detaching(&mut owner).unwrap();
    if completed {
        let answer = SdkValue::map([
            ("kind", SdkValue::text("Unmounted")),
            ("cleanup", SdkValue::text("Held")),
        ]);
        unmount_guard::finish(&owner, MOUNT, &Ok(answer), false).unwrap();
    }
    drop(owner);
    let cmd = command(&home);
    let before = std::fs::read(&cmd).unwrap();
    // The daemon has sampled Status. Change the witness under the turn
    // before returning that snapshot, without a sleep or scheduler race.
    let record = file.clone();
    let lease = Arc::new(Mutex::new(None));
    let competing = lease.clone();
    *mode.lock().unwrap() = Mode {
        pending_release,
        staged: !pending_release,
        recovery: true,
        on_status: Some(Arc::new(move || {
            let _turn = discovery::guard(&state.directory).unwrap();
            match change {
                Change::Delete => std::fs::remove_file(&record).unwrap(),
                Change::Replace => drop(unmount_guard::begin(&state, token(), MOUNT).unwrap()),
                Change::Lease => {
                    *competing.lock().unwrap() =
                        Some(unmount_guard::begin(&state, token(), MOUNT).unwrap());
                }
                Change::Daemon => keys::save_daemon_keys(
                    &discovery::daemon_dir(&state.directory, "shop"),
                    &SdkValue::map([("instance", SdkValue::Bytes(vec![9; 32]))]),
                )
                .unwrap(),
                Change::Token => {
                    let id = layerfs_protocol::sdk::hex(&[9; 32]);
                    let json = record.with_file_name(format!("{id}.json"));
                    std::fs::remove_file(record.with_extension("json")).unwrap();
                    WorkspaceRecord::mounted(id, None, ("api", "shop"), ("agent", MOUNT), 8)
                        .write(&json)
                        .unwrap();
                }
            }
        })),
        ..Default::default()
    };
    let start = std::time::Instant::now();
    let result = unmount(&home);
    assert!(start.elapsed() < Duration::from_secs(10));
    assert_eq!(*sent.lock().unwrap(), ["status"], "{result:?}");
    assert_eq!(std::fs::read(cmd).unwrap(), before);
    assert_eq!(file.exists(), !matches!(change, Change::Delete));
    if matches!(change, Change::Lease | Change::Replace) {
        assert!(records::load(&file).unwrap().get_bool("revoking"));
    }
    if matches!(change, Change::Lease) {
        assert!(lease.lock().unwrap().take().is_some());
        assert_eq!(result.unwrap_err().code, "Unknown");
    }
    if matches!(change, Change::Token) {
        let id = layerfs_protocol::sdk::hex(&[9; 32]);
        assert!(file.with_file_name(format!("{id}.json")).exists());
    } else {
        assert!(json_path(&home).exists());
    }
    cleanup(&home);
}

#[test]
fn abandoned_v0_witness_survives_a_later_missing_probe() {
    let (home, sent, mode, record) = mounted("legacy-elapsed");
    records::save(
        &record,
        SdkValue::map([
            ("state", SdkValue::text("Unmounting")),
            ("startedMs", SdkValue::Int(7)),
            ("path", SdkValue::text(MOUNT)),
        ]),
    )
    .unwrap();
    *mode.lock().unwrap() = Mode {
        missing: true,
        recovery: true,
        on_status: Some(Arc::new(|| {
            // Cross a clock tick after the first projection, before the second.
            let tick = layerfs_home::disk::now_ms();
            let deadline = std::time::Instant::now() + Duration::from_secs(1);
            while layerfs_home::disk::now_ms() == tick {
                assert!(std::time::Instant::now() < deadline);
                std::thread::yield_now();
            }
        })),
        ..Default::default()
    };
    let answer = unmount(&home).unwrap();
    assert_eq!(answer.get_text("commit"), Some("unknown"));
    assert_eq!(*sent.lock().unwrap(), ["status"]);
    assert!(!json_path(&home).exists());
    terminal(&record);
    cleanup(&home);
}

#[test]
fn failed_lazy_detach_allows_a_second_force_only_for_the_original_mount() {
    let (home, sent, mode, record) = mounted("lazy-detach");
    let cmd = command(&home);
    mode.lock().unwrap().still_mounted = true;
    let error = unmount(&home).unwrap_err();
    assert_eq!(
        error.detail.get_text("phase"),
        Some("unmount:still_mounted")
    );
    assert!(layerfs_sandbox::record::exec::read(&cmd)
        .unwrap()
        .unwrap()
        .cancel
        .is_some());
    assert!(record.exists() && json_path(&home).exists());
    assert!(layerfs_sandbox::record::unmount_guard::admits(
        &records::load(&record).unwrap()
    ));
    mode.lock().unwrap().complete = true;
    unmount(&home).unwrap();
    assert_eq!(
        *sent.lock().unwrap(),
        ["revoke", "force", "revoke", "force"]
    );
    assert!(!json_path(&home).exists());
    cleanup(&home);
}

#[test]
fn a_finished_unmount_is_neither_saved_nor_replayed() {
    use layerfs_sandbox::record::unmount_guard;
    let (home, sent, mode, record) = mounted("repeat-after-clean-finish");
    mode.lock().unwrap().clean_close = true;
    let id = layerfs_protocol::sdk::hex(&token().workspace.to_bytes());
    let by_id = || {
        dispatch::call(
            host(&home),
            Call::Unmount {
                path: Some(id.clone()),
            },
        )
    };
    let first = by_id().unwrap();
    assert_eq!(first.get_text("kind"), Some("Unmounted"), "{first:?}");
    assert_eq!(first.get_text("cleanup"), None, "{first:?}");
    assert!(!json_path(&home).exists(), "live record unlinked");
    assert!(!record.exists(), "completed answer is not kept on disk");
    assert!(
        !record.with_extension("unmount-lock").exists(),
        "its lock file is not left behind either"
    );
    let calls_after_first = sent.lock().unwrap().clone();
    mode.lock().unwrap().recovery = true;

    assert_eq!(by_id().unwrap_err().code, "NotMounted");
    assert_eq!(unmount(&home).unwrap_err().code, "NotMounted");
    assert_eq!(
        *sent.lock().unwrap(),
        calls_after_first,
        "no revoke, detach or probe reaches the daemon after completion"
    );

    let state = layerfs_sandbox::lifecycle::registry::sandbox(&host(&home)).unwrap();
    unmount_guard::prune(&state).unwrap();
    assert_eq!(by_id().unwrap_err().code, "NotMounted");
    cleanup(&home);
}

#[test]
fn a_lost_reply_after_detach_keeps_unknown_commit_evidence_without_detach_replay() {
    // Daemon detached, then dropped the reply: detach is proven complete by
    // Status, but Commit outcome is unknown and stays protected.
    let (home, sent, mode, record) = mounted("lost-after-detach-commit-unknown");
    mode.lock().unwrap().process_then_drop = true;
    let id = layerfs_protocol::sdk::hex(&token().workspace.to_bytes());
    let by_id = || {
        dispatch::call(
            host(&home),
            Call::Unmount {
                path: Some(id.clone()),
            },
        )
    };
    let lost = by_id().expect_err("a lost reply never claims a known success");
    assert_eq!(lost.code, "Unavailable", "{lost:?}");
    assert_eq!(lost.detail.get_text("outcome"), Some("unknown"));
    let kept = records::load(&record).expect("uncertain outcome keeps its witness");
    assert_eq!(kept.get_text("state"), Some("Unmounted"));
    assert!(
        !forceable(&kept),
        "detach proven done is never forced again"
    );
    let calls = sent.lock().unwrap().clone();

    // A repeat never resends detach and never claims a known Commit.
    let second = by_id();
    let calls_now = sent.lock().unwrap().clone();
    assert_eq!(
        calls_now.iter().filter(|name| **name == "force").count(),
        calls.iter().filter(|name| **name == "force").count(),
        "a repeat never resends force after detach completed"
    );
    let second = second.expect("an unknown-Commit receipt is answered, never forgotten");
    assert_eq!(second.get_text("commit"), Some("unknown"), "{second:?}");
    assert!(record.exists(), "the repeat keeps the witness");
    assert_eq!(
        *sent.lock().unwrap(),
        calls,
        "a repeat of an unknown-Commit receipt sends nothing to the daemon"
    );
    cleanup(&home);

    // Daemon never detached (connection dropped before the effect): witness
    // stays uncertain and a repeat reports Unknown, never a replayed Ok.
    let (home, sent, mode, record) = mounted("lost-before-detach-repeat");
    mode.lock().unwrap().drop = true;
    assert_eq!(unmount(&home).unwrap_err().code, "Unavailable");
    assert!(!forceable(&records::load(&record).unwrap()));
    assert_eq!(unmount(&home).unwrap_err().code, "Unknown");
    assert_eq!(*sent.lock().unwrap(), ["revoke", "force"]);
    cleanup(&home);
}

#[test]
fn interrupted_store_cleanup_keeps_its_receipt_until_store_cleanup_finishes() {
    use layerfs_sandbox::record::unmount_guard;
    let (home, _sent, mode, record) = mounted("interrupted-store-cleanup");
    mode.lock().unwrap().complete = true;
    let id = layerfs_protocol::sdk::hex(&token().workspace.to_bytes());
    let by_id = || {
        dispatch::call(
            host(&home),
            Call::Unmount {
                path: Some(id.clone()),
            },
        )
    };
    let first = by_id().unwrap();
    assert_eq!(first.get_text("cleanup"), Some("Held"));
    assert!(record.exists(), "pending Store release keeps its receipt");
    assert!(!json_path(&home).exists());

    // Store cleanup interrupted/pending (Commit may still publish): prune
    // cannot reclaim the receipt and repeats do not report a clean finish.
    mode.lock().unwrap().pending_release = true;
    mode.lock().unwrap().missing = false;
    let state = layerfs_sandbox::lifecycle::registry::sandbox(&host(&home)).unwrap();
    unmount_guard::prune(&state).unwrap();
    assert!(record.exists(), "interrupted Store cleanup blocks removal");
    let during = by_id().unwrap();
    assert_eq!(during.get_text("cleanup"), Some("Held"));
    assert!(record.exists());

    // Store cleanup proven finished by the daemon: prune reclaims the
    // evidence and later repeats answer NotMounted.
    mode.lock().unwrap().pending_release = false;
    mode.lock().unwrap().missing = true;
    unmount_guard::prune(&state).unwrap();
    assert!(
        !record.exists(),
        "finished Store cleanup lets prune reclaim"
    );
    assert_eq!(by_id().unwrap_err().code, "NotMounted");
    cleanup(&home);
}

#[test]
fn a_delayed_repeat_after_remount_never_touches_the_replacement() {
    let (home, sent, mode, _record) = mounted("delayed-repeat-remount");
    mode.lock().unwrap().clean_close = true;
    let id = layerfs_protocol::sdk::hex(&token().workspace.to_bytes());
    dispatch::call(
        host(&home),
        Call::Unmount {
            path: Some(id.clone()),
        },
    )
    .unwrap();
    assert!(!json_path(&home).exists());

    // A replacement Workspace now occupies the old mount path.
    let replacement = layerfs_protocol::sdk::hex(&[7; 32]);
    let state = layerfs_sandbox::lifecycle::registry::sandbox(&host(&home)).unwrap();
    let live = state
        .directory
        .join("workspace")
        .join(format!("{replacement}.json"));
    WorkspaceRecord::mounted(
        replacement.clone(),
        Some("replacement"),
        ("api", "shop"),
        ("agent", MOUNT),
        8,
    )
    .write(&live)
    .unwrap();

    let calls = sent.lock().unwrap().clone();
    let late_by_id = dispatch::call(
        host(&home),
        Call::Unmount {
            path: Some(id.clone()),
        },
    );
    assert_eq!(late_by_id.unwrap_err().code, "NotMounted");
    // A request carrying the old expected generation through machine unmount.
    let late_expected =
        layerfs_workspace::machine::serve::unmount(&host(&home), Some(MOUNT), Some(&id));
    assert_eq!(late_expected.unwrap_err().code, "NotMounted");
    assert!(live.exists(), "the replacement's live record is untouched");
    assert_eq!(
        *sent.lock().unwrap(),
        calls,
        "a late repeat of the old id sends nothing to the daemon"
    );
    cleanup(&home);
}

#[test]
fn owner_finishing_during_status_is_not_mounted_without_a_second_detach() {
    use layerfs_sandbox::record::unmount_guard;
    let (home, sent, mode, file) = mounted("finish-during-status");
    let state = layerfs_sandbox::lifecycle::registry::sandbox(&host(&home)).unwrap();
    let owner = unmount_guard::begin(&state, token(), MOUNT).unwrap();
    let answer = SdkValue::map([("kind", SdkValue::text("Unmounted"))]);
    unmount_guard::finish(&owner, MOUNT, &Ok(answer), false).unwrap();
    *mode.lock().unwrap() = Mode {
        recovery: true,
        missing: true,
        on_status: Some(Arc::new(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            unmount_guard::cleanup(&state, token(), deadline).unwrap();
            unmount_guard::forget_finished(&state, token()).unwrap();
        })),
        ..Default::default()
    };
    assert_eq!(unmount(&home).unwrap_err().code, "NotMounted");
    assert_eq!(*sent.lock().unwrap(), ["status"]);
    assert!(!file.exists() && !json_path(&home).exists());
    drop(owner);
    cleanup(&home);
}

#[test]
fn join_after_finished_owner_reports_not_mounted_without_dispatch() {
    use layerfs_sandbox::record::unmount_guard;
    let (home, sent, _mode, _record) = mounted("join-finished-owner");
    let state = layerfs_sandbox::lifecycle::registry::sandbox(&host(&home)).unwrap();
    let owner = unmount_guard::begin(&state, token(), MOUNT).unwrap();
    let worker_state = state.clone();
    let worker = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(80));
        let answer = SdkValue::map([("kind", SdkValue::text("Unmounted"))]);
        unmount_guard::finish(&owner, MOUNT, &Ok(answer), false).unwrap();
        unmount_guard::cleanup(
            &worker_state,
            token(),
            std::time::Instant::now() + Duration::from_secs(2),
        )
        .unwrap();
        unmount_guard::forget_finished(&worker_state, token()).unwrap();
    });
    match unmount(&home) {
        Ok(pending) => assert!(pending.get_bool("cleanupPending"), "{pending:?}"),
        Err(error) => assert_eq!(error.code, "NotMounted"),
    }
    worker.join().unwrap();
    let after = unmount(&home).expect_err("a finished and forgotten unmount answers NotMounted");
    assert_eq!(after.code, "NotMounted");
    assert!(
        sent.lock().unwrap().is_empty(),
        "a joined repeat never dispatches"
    );
    cleanup(&home);
}

#[test]
fn queued_or_unobserved_forced_cleanup_is_kept_until_gone() {
    use layerfs_sandbox::record::unmount_guard;
    let (home, _sent, _mode, record) = mounted("forced-cleanup-not-finished");
    let state = layerfs_sandbox::lifecycle::registry::sandbox(&host(&home)).unwrap();
    for (cleanup, kept) in [
        ("Held", true),
        ("Queued", true),
        ("Unobserved", true),
        ("Gone", false),
    ] {
        records::save(
            &record,
            SdkValue::map([
                ("v", SdkValue::Int(1)),
                ("state", SdkValue::text("Unmounted")),
                ("path", SdkValue::text(MOUNT)),
                ("controlCleanup", SdkValue::Bool(false)),
                (
                    "answer",
                    SdkValue::map([
                        ("kind", SdkValue::text("ForceUnmounted")),
                        ("cleanup", SdkValue::text(cleanup)),
                        ("commit", SdkValue::text("abc123")),
                    ]),
                ),
            ]),
        )
        .unwrap();
        unmount_guard::forget_finished(&state, token()).unwrap();
        assert_eq!(record.exists(), kept, "cleanup={cleanup} receipt retention");
    }

    // Positive control: an ordinary clean close has no `cleanup` field.
    records::save(
        &record,
        SdkValue::map([
            ("v", SdkValue::Int(1)),
            ("state", SdkValue::text("Unmounted")),
            ("path", SdkValue::text(MOUNT)),
            ("controlCleanup", SdkValue::Bool(false)),
            (
                "answer",
                SdkValue::map([("kind", SdkValue::text("Unmounted"))]),
            ),
        ]),
    )
    .unwrap();
    unmount_guard::forget_finished(&state, token()).unwrap();
    assert!(!record.exists(), "ordinary finished unmount is forgotten");
    cleanup(&home);
}

#[test]
fn forget_finished_propagates_receipt_read_errors() {
    use layerfs_sandbox::record::unmount_guard;
    let (home, _sent, _mode, record) = mounted("forget-finished-read-error");
    let state = layerfs_sandbox::lifecycle::registry::sandbox(&host(&home)).unwrap();

    // Corrupt non-Answer bytes (mode 0600 so private() passes and decode fails).
    std::fs::write(&record, b"{not a daemon Answer").unwrap();
    std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o600)).unwrap();
    unmount_guard::forget_finished(&state, token())
        .expect_err("an undecodable receipt must return Err, not Ok(())");
    assert!(record.exists(), "an unread receipt is never deleted");

    // Unsupported receipt version refused by observed().
    records::save(
        &record,
        SdkValue::map([
            ("v", SdkValue::Int(99)),
            ("state", SdkValue::text("Unmounted")),
            ("path", SdkValue::text(MOUNT)),
            ("controlCleanup", SdkValue::Bool(false)),
        ]),
    )
    .unwrap();
    unmount_guard::forget_finished(&state, token())
        .expect_err("an unsupported receipt version must return Err");
    assert!(
        record.exists(),
        "an unsupported receipt version is never deleted"
    );

    // Positive control: a readable finished receipt is forgotten.
    records::save(
        &record,
        SdkValue::map([
            ("v", SdkValue::Int(1)),
            ("state", SdkValue::text("Unmounted")),
            ("path", SdkValue::text(MOUNT)),
            ("controlCleanup", SdkValue::Bool(false)),
            (
                "answer",
                SdkValue::map([("kind", SdkValue::text("Unmounted"))]),
            ),
        ]),
    )
    .unwrap();
    unmount_guard::forget_finished(&state, token()).unwrap();
    assert!(!record.exists(), "readable finished receipt is forgotten");
    cleanup(&home);
}
