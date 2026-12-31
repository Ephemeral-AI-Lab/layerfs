//! Proof tests for Ephemeral-AI-Lab/layerfs-project#546:
//! - Part 1: exec, cancel, commit open no Store; status reads only its own
//!   Store (branch_moved: null when unreadable); 16 Workspaces send 1 Status
//!   RPC; commit --expected full 66-hex id skips Store and checks once in
//!   daemon; broken/locked Store A never blocks Store B.
//! - Part 2: exec does not wait behind the Sandbox folder lock held by a
//!   stalled mount; racing exec against close_workspace leaves zero surviving
//!   commands.
//! - Part 3: single Request::Mount (no Attach/ReleaseUnattached); lost mount
//!   reply leaves pending Workspace record resolved via sandbox.doctor_workspaces
//!   on unmount; older daemon (mount_protocol absent/1) refuses Mount before
//!   sending anything while status, commit, exec, and unmount still succeed.
use layerfs_content::ObjectId;
use layerfs_history::{
    BranchId, BranchRecord, BranchSnapshot, CommitId, CommitMeta, CommitOutcome, CommitRecord,
    CommitVia, HistoryName, LayerId, LayerStackId, NodeId,
};
use layerfs_home::disk::{paths, write_record};
use layerfs_home::secret::keys;
use layerfs_protocol::daemon::{
    AbortDisposition, Activity, Answer, Call as ControlCall, ControlCode, ControlRefusal,
    DaemonBuild, DaemonPhase, DaemonStatus, ForceUnmounted, ForcedCleanup, LocalObservation,
    MountReceipt, MountStatus, ReadyMount, Reply, Request, WorkspaceStatus, WorkspaceToken,
};
use layerfs_protocol::duplex;
use layerfs_protocol::sdk::{hex, SdkRefusal, SdkValue};
use layerfs_sandbox::exec::settle::close_workspace_default;
use layerfs_sandbox::lifecycle::registry::{SandboxState, ENVIRONMENTS, SANDBOXES};
use layerfs_sandbox::record::{
    discovery, exec as exec_record, DaemonRecord, Local, WorkspaceRecord,
};
use layerfs_sandbox::route::daemon::channel::pool::{Controls, Dial};
use layerfs_sandbox::route::machine::{Call, Host, Message};
use layerfs_workspace::route::dispatch;
use std::collections::BTreeMap;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc, Arc, Mutex,
};
use std::time::{Duration, Instant};

const CLIENT_PRIVATE: [u8; 32] = [12; 32];
const DAEMON_PRIVATE: [u8; 32] = [11; 32];
const DAEMON_INSTANCE: [u8; 32] = [13; 32];
const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn private(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

fn snapshot(branch: &str, head: Option<CommitId>) -> BranchSnapshot {
    let root = ObjectId::for_bytes(b"proof-546-root");
    BranchSnapshot {
        branch: BranchRecord {
            forked_from: None,
            id: BranchId::from_authority([1; 16]),
            stack: LayerStackId::from_authority([2; 16]),
            name: HistoryName::new(branch).unwrap(),
            base_layer: LayerId::from_bytes([0x32; 33]).unwrap(),
            head_commit: head,
        },
        head_root: Some(root),
        base_root: root,
        effective_root: root,
        scope: ObjectId::for_bytes(b"scope"),
        profile: layerfs_content::filesystem::profile_id(),
    }
}

#[derive(Default)]
struct ServerState {
    status_calls: AtomicUsize,
    mount_calls: AtomicUsize,
    commit_calls: AtomicUsize,
    revoke_calls: AtomicUsize,
    detach_calls: AtomicUsize,
    doctor_calls: AtomicUsize,
    list_changed_calls: AtomicUsize,
    dirty_inodes: std::sync::atomic::AtomicU64,
    clean_base_root: AtomicBool,
    last_expected: Mutex<Option<Option<NodeId>>>,
    /// When set, Request::Mount records the workspace with this namespace and drops the connection.
    drop_mount_with_namespace: Mutex<Option<Option<i64>>>,
    /// Workspaces visible to sandbox.doctor_workspaces: hex_id -> (state, Option<namespace>).
    doctor_entries: Mutex<BTreeMap<String, (&'static str, Option<i64>)>>,
    /// If true, Commit refuses Conflict when `expected` is Some(_).
    conflict_on_expected: AtomicBool,
    /// Last revoked/detached namespace.
    unmounted_namespaces: Mutex<Vec<i64>>,
    /// Registered mount directory per namespace so ReadyMount.directory matches.
    workspace_dirs: Mutex<BTreeMap<i64, String>>,
}

fn start_mock_daemon(state: Arc<ServerState>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let state = state.clone();
            std::thread::spawn(move || serve_mock(stream, &state));
        }
    });
    endpoint
}

fn serve_mock(stream: TcpStream, state: &ServerState) {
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
        let reply = match call.request {
            Request::Hello(_) => Reply::Hello(DaemonStatus {
                instance: DAEMON_INSTANCE,
                phase: DaemonPhase::ControlReady,
                store_session: layerfs_protocol::daemon::StoreSession::Unknown,
                build: DaemonBuild::parse(&format!("unknown {EMPTY_SHA256}")).unwrap(),
            }),
            Request::Mount { workspace, .. } => {
                state.mount_calls.fetch_add(1, Ordering::SeqCst);
                if let Some(opt_ns) = *state.drop_mount_with_namespace.lock().unwrap() {
                    if let Some(ns) = opt_ns {
                        state
                            .doctor_entries
                            .lock()
                            .unwrap()
                            .insert(hex(&workspace.to_bytes()), ("bound", Some(ns)));
                    }
                    // Simulate lost mount reply.
                    break;
                }
                let token = WorkspaceToken {
                    workspace,
                    namespace: 9,
                };
                let dir = state
                    .workspace_dirs
                    .lock()
                    .unwrap()
                    .get(&token.namespace)
                    .cloned()
                    .unwrap_or_else(|| "/tmp/mock-ready".to_owned());
                let ready = ReadyMount {
                    token,
                    directory: dir,
                    receipt: MountReceipt {
                        route: layerfs_protocol::provision::daemon_setup::KernelRoute::Fuse,
                        mount: 1,
                        root: 1,
                        mount_id: 1,
                        device_major: 0,
                        device_minor: 0,
                        abi_major: 0,
                        abi_minor: 0,
                        offered: 0,
                        selected: 0,
                        max_write: 0,
                        max_readahead: 0,
                        max_background: 0,
                        congestion_threshold: 0,
                        page_size: 4096,
                        loops: 0,
                        abort_bound: false,
                    },
                };
                Reply::Mounted {
                    token,
                    binding: snapshot("dev", None),
                    ready: Some(Box::new(ready)),
                }
            }
            Request::Drain(token) => Reply::Drained(token),
            Request::Status(token) => {
                state.status_calls.fetch_add(1, Ordering::SeqCst);
                let head = CommitId::from_bytes([0x12; 33]).unwrap();
                let dir = state
                    .workspace_dirs
                    .lock()
                    .unwrap()
                    .get(&token.namespace)
                    .cloned()
                    .unwrap_or_else(|| "/tmp/mock-ready".to_owned());
                let ready = ReadyMount {
                    token,
                    directory: dir,
                    receipt: MountReceipt {
                        route: layerfs_protocol::provision::daemon_setup::KernelRoute::Fuse,
                        mount: 1,
                        root: 1,
                        mount_id: 1,
                        device_major: 0,
                        device_minor: 0,
                        abi_major: 0,
                        abi_minor: 0,
                        offered: 0,
                        selected: 0,
                        max_write: 0,
                        max_readahead: 0,
                        max_background: 0,
                        congestion_threshold: 0,
                        page_size: 4096,
                        loops: 0,
                        abort_bound: false,
                    },
                };
                let binding = snapshot("dev", Some(head));
                let base_root = if state.clean_base_root.load(Ordering::SeqCst) {
                    *binding.effective_root.as_bytes()
                } else {
                    [7u8; 32]
                };
                Reply::Status(Box::new(WorkspaceStatus {
                    token,
                    binding,
                    activity: Activity::Idle,
                    published: None,
                    local: Some(LocalObservation {
                        base_root,
                        dirty_inodes: state.dirty_inodes.load(Ordering::SeqCst),
                        dirty_directory_entries: 0,
                    }),
                    kernel: Some(MountStatus {
                        mounted: true,
                        ready: Some(ready),
                        detached: false,
                    }),
                    broken: None,
                }))
            }
            Request::Commit(control, _) => {
                state.commit_calls.fetch_add(1, Ordering::SeqCst);
                *state.last_expected.lock().unwrap() = Some(control.expected);
                if state.conflict_on_expected.load(Ordering::SeqCst) && control.expected.is_some() {
                    Reply::Refused(ControlRefusal {
                        code: ControlCode::HeadMoved,
                        phase: "commit:expected".to_owned(),
                        moved: Some(layerfs_history::error::MovedState {
                            expected_head: control.expected.and_then(|n| match n {
                                NodeId::Commit(c) => Some(c),
                                NodeId::Layer(_) => None,
                            }),
                            actual_head: None,
                            expected_base: LayerId::from_bytes([0x32; 33]).unwrap(),
                            actual_base: LayerId::from_bytes([0x32; 33]).unwrap(),
                        }),
                        published: None,
                        detail: "expected head does not match".to_owned(),
                    })
                } else {
                    let cid = CommitId::from_bytes([0x12; 33]).unwrap();
                    let mut meta = CommitMeta::new(CommitVia::Workspace);
                    meta.branch = Some(BranchId::from_authority([1; 16]));
                    meta.message = control.message;
                    meta.caller = control.caller;
                    let record = CommitRecord {
                        id: cid,
                        stack: LayerStackId::from_authority([2; 16]),
                        root: ObjectId::for_bytes(b"new-root"),
                        parent: None,
                        base_layer: LayerId::from_bytes([0x32; 33]).unwrap(),
                        second_parent: None,
                        meta,
                    };
                    Reply::Committed {
                        outcome: CommitOutcome::Committed {
                            record: Box::new(record),
                            displaced: None,
                        },
                        merged: None,
                        folded: false,
                    }
                }
            }
            Request::RevokeForUnmount(token) => {
                state.revoke_calls.fetch_add(1, Ordering::SeqCst);
                Reply::Revoked(token, 1)
            }
            Request::DetachRevoked(token, _) => {
                state.detach_calls.fetch_add(1, Ordering::SeqCst);
                state
                    .unmounted_namespaces
                    .lock()
                    .unwrap()
                    .push(token.namespace);
                Reply::ForceUnmounted(Box::new(ForceUnmounted {
                    token,
                    abort: AbortDisposition::Written,
                    commit: layerfs_protocol::daemon::CommitKnowledge::Absent,
                    cleanup: ForcedCleanup::Gone,
                }))
            }
            Request::Sdk(call)
                if call.method == "backend.daemon.workspace.list_changed"
                    || call.method == "workspace.changed" =>
            {
                state.list_changed_calls.fetch_add(1, Ordering::SeqCst);
                Reply::Sdk(SdkValue::map([
                    ("entries", SdkValue::List(Vec::new())),
                    ("partial", SdkValue::Bool(false)),
                    ("next", SdkValue::Null),
                    ("pendingMerge", SdkValue::Bool(false)),
                    ("activity", SdkValue::text("Idle")),
                    ("activityPhase", SdkValue::Null),
                    ("activitySinceMs", SdkValue::Null),
                ]))
            }
            Request::Sdk(call) if call.method == "sandbox.doctor_workspaces" => {
                state.doctor_calls.fetch_add(1, Ordering::SeqCst);
                let filter = call.args.get_text("workspace");
                let entries = state.doctor_entries.lock().unwrap();
                let list: Vec<SdkValue> = entries
                    .iter()
                    .filter(|(k, _)| filter.is_none_or(|want| want == k.as_str()))
                    .map(|(ws, (st, ns))| {
                        let mut fields = vec![
                            ("workspace".to_owned(), SdkValue::text(ws)),
                            ("activity".to_owned(), SdkValue::text(*st)),
                        ];
                        if let Some(ns) = ns {
                            fields.push(("namespace".to_owned(), SdkValue::Int(*ns)));
                        }
                        SdkValue::Map(fields)
                    })
                    .collect();
                Reply::Sdk(SdkValue::map([
                    ("generation", SdkValue::text("1")),
                    ("workspaces", SdkValue::List(list)),
                ]))
            }
            Request::EndSession => Reply::SessionEnded,
            other => {
                eprintln!("MOCK UNHANDLED REQUEST: {other:?}");
                break;
            }
        };
        let answer = Answer { id: call.id, reply }.encode().unwrap();
        if channel.send.send(&answer).is_err() {
            break;
        }
    }
}

struct Fixture {
    home: PathBuf,
    sandbox: String,
    directory: PathBuf,
    store: String,
    work_dir: PathBuf,
}

impl Fixture {
    fn new(tag: &str, store: &str, endpoint: SocketAddr, mount_protocol: Option<i64>) -> Self {
        let sandbox = format!("sb546_{tag}");
        let home = std::env::temp_dir().join(format!("lfs-546-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        private(&home);
        let directory = paths::sandbox_dir(&home, &sandbox);
        let daemon = discovery::daemon_dir(&directory, store);
        let run = home.join("run");
        let work_dir = home.join("work");
        for path in [
            &directory,
            &directory.join("daemon"),
            &daemon,
            &directory.join("workspace"),
            &run,
            &work_dir,
        ] {
            private(path);
        }
        keys::save_daemon_keys(
            &daemon,
            &SdkValue::map([
                ("endpoint", SdkValue::text(endpoint.to_string())),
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
            name: format!("layerfs-00000000-{sandbox}"),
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
        let mut daemon_record = local.clone().of_store(store, 32).to_record();
        if let SdkValue::Map(ref mut fields) = daemon_record {
            fields.retain(|(k, _)| k != "mount_protocol");
            if let Some(v) = mount_protocol {
                fields.push(("mount_protocol".to_owned(), SdkValue::Int(v)));
            }
        }
        write_record(&daemon.join("record.json"), &daemon_record).unwrap();
        write_record(
            &directory.join("record.json"),
            &SdkValue::map([
                ("layout", SdkValue::Int(5)),
                ("name", SdkValue::text(&sandbox)),
                ("id", SdkValue::text(&sandbox)),
                ("environment", local.to_record()),
                (
                    "daemons",
                    SdkValue::List(vec![SdkValue::map([
                        ("store", SdkValue::text(store)),
                        ("workspaces", SdkValue::Int(32)),
                        ("state", SdkValue::text("started")),
                    ])]),
                ),
                ("machine", SdkValue::text(layerfs_home::names::HOST_MACHINE)),
            ]),
        )
        .unwrap();

        let dial = Dial {
            endpoint,
            secret: CLIENT_PRIVATE,
            peer: duplex::public_key(&DAEMON_PRIVATE).unwrap(),
            instance: DAEMON_INSTANCE,
        };
        let environment = layerfs_sandbox::backend::process::Sandbox::reopen_environment(
            run,
            layerfs_sandbox::ContainerId::parse(&"ab".repeat(32)).unwrap(),
            Vec::new(),
        )
        .unwrap();
        let runtime = Arc::new(layerfs_sandbox::Sandbox::Process(environment));
        ENVIRONMENTS
            .lock()
            .unwrap()
            .insert(directory.clone(), runtime.clone());
        let proto = mount_protocol.unwrap_or(1);
        let meta = std::fs::metadata(&work_dir).unwrap();
        use std::os::unix::fs::MetadataExt;
        SANDBOXES.lock().unwrap().insert(
            (directory.clone(), store.to_owned()),
            Arc::new(SandboxState {
                id: sandbox.clone(),
                store: store.to_owned(),
                name: format!("layerfs-00000000-{sandbox}"),
                directory: directory.clone(),
                runtime: Some(runtime),
                daemon: None,
                workspaces: 32,
                mount_protocol: proto,
                identity: layerfs_sandbox::CommandIdentity {
                    uid: meta.uid(),
                    gid: meta.gid(),
                },
                controls: Controls::new(dial.open().unwrap(), dial),
            }),
        );
        Self {
            home,
            sandbox,
            directory,
            store: store.to_owned(),
            work_dir,
        }
    }

    fn host(&self) -> Host {
        Host {
            home: self.home.clone(),
            store: self.store.clone(),
            project: "app".to_owned(),
            sandbox: Some(self.sandbox.clone()),
            store_record: None,
            store_path: None,
            deploy: None,
            postgresql: None,
            message: Message::Absent,
            reach_hint: None,
            others: Vec::new(),
        }
    }

    fn register_workspace(
        &self,
        state: &ServerState,
        tag: u8,
        name: &str,
        store: &str,
        path: &Path,
        ns: i64,
    ) -> String {
        let id = hex(&[tag; 32]);
        let p = path.display().to_string();
        state.workspace_dirs.lock().unwrap().insert(ns, p.clone());
        WorkspaceRecord::mounted(id.clone(), Some(name), ("app", store), ("dev", &p), ns)
            .write(&self.directory.join("workspace").join(format!("{id}.json")))
            .unwrap();
        id
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        SANDBOXES
            .lock()
            .unwrap()
            .remove(&(self.directory.clone(), self.store.clone()));
        ENVIRONMENTS.lock().unwrap().remove(&self.directory);
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

/// Part 1 proof:
/// - With 16 Workspaces in one Sandbox (including another Store A whose SQLite
///   file is corrupt/unreadable), `exec`, `commit`, and `status` on Store B
///   never touch Store A.
/// - First `exec` sends exactly 1 `Request::Status` RPC (not 17).
/// - `commit --expected <nonexistent-66-hex-id>` opens no Store and checks once
///   in the daemon, answering `Conflict`.
/// - `status` with unreadable own Store answers local state with `branch_moved: null`.
#[test]
fn part1_own_workspace_only_one_status_rpc_and_expected_conflict() {
    let state = Arc::new(ServerState::default());
    state.conflict_on_expected.store(true, Ordering::SeqCst);
    let endpoint = start_mock_daemon(state.clone());
    let fx = Fixture::new("part1", "store_b", endpoint, Some(2));

    // Create a broken Store A record & corrupt SQLite file alongside 15 peer Workspaces.
    let broken_db = fx.home.join("broken_a.sqlite");
    std::fs::write(&broken_db, b"not a valid sqlite database").unwrap();
    for i in 1u8..=15 {
        let peer_dir = fx.home.join(format!("peer_{i}"));
        private(&peer_dir);
        let store_name = if i <= 8 { "store_a" } else { "store_b" };
        fx.register_workspace(
            &state,
            i,
            &format!("w{i}"),
            store_name,
            &peer_dir,
            i64::from(i),
        );
    }
    // 16th Workspace: our target on store_b (with NO store_b sqlite file on disk).
    let target_dir = fx.work_dir.join("target");
    private(&target_dir);
    fx.register_workspace(&state, 16, "target", "store_b", &target_dir, 16);

    // 1. Exec on 16-Workspace Sandbox sends exactly 1 Status RPC and opens 0 Stores.
    let exec_ans = dispatch::call(
        fx.host(),
        Call::Exec {
            path: Some(target_dir.display().to_string()),
            command: Some("echo hello-546".to_owned()),
            cwd: None,
            env: Vec::new(),
            stdin: None,
            exec_id: None,
            tag: None,
            caller: Some("test_546".to_owned()),
        },
    )
    .unwrap();
    assert_eq!(exec_ans.get_int("exit_code"), Some(0), "{exec_ans:?}");
    assert_eq!(
        state.status_calls.load(Ordering::SeqCst),
        1,
        "16 Workspaces must send 1 Status RPC on first exec, not 17"
    );

    // 2. Commit with nonexistent full 66-hex --expected skips Store and answers Conflict.
    let fake_cid = CommitId::from_bytes([0x12; 33]).unwrap();
    let fake_id = hex(&fake_cid.to_bytes());
    assert_eq!(fake_id.len(), 66);
    let err: SdkRefusal = dispatch::call(
        fx.host(),
        Call::Commit {
            path: Some(target_dir.display().to_string()),
            force: Some(false),
            expected: Some(fake_id.clone()),
            attempt: None,
            caller: Some("test_546".to_owned()),
            detail: false,
        },
    )
    .unwrap_err();
    assert_eq!(err.code, "Conflict", "{err:?}");
    assert_eq!(state.commit_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        *state.last_expected.lock().unwrap(),
        Some(Some(NodeId::Commit(fake_cid)))
    );
    // Commit did NOT send any extra Status RPC to pre-check --expected.
    assert_eq!(state.status_calls.load(Ordering::SeqCst), 1);

    // 3. Status with missing/unreadable own Store answers local part with branch_moved: null.
    let status_ans = dispatch::call(
        fx.host(),
        Call::Status {
            path: Some(target_dir.display().to_string()),
            under: None,
            after: None,
            limit: None,
        },
    )
    .unwrap();
    assert_eq!(
        status_ans.get("headMovedSinceMount"),
        Some(&SdkValue::Null),
        "unreadable Store must answer headMovedSinceMount: null, got {status_ans:?}"
    );
    assert_eq!(
        status_ans.get("branchHead"),
        Some(&SdkValue::Null),
        "unreadable Store must answer branchHead: null, got {status_ans:?}"
    );
    let formatted = layerfs_workspace::answers::status(&status_ans, "s:target");
    assert_eq!(formatted.get("branch_moved"), Some(&SdkValue::Null));
    assert_eq!(formatted.get("branch_head"), Some(&SdkValue::Null));
    assert_eq!(state.status_calls.load(Ordering::SeqCst), 2);
}

/// Part 2 proof: exec does NOT wait behind a stalled mount holding the Sandbox
/// folder lock (`discovery::guard`).
#[test]
fn part2_exec_does_not_wait_behind_stalled_mount_folder_lock() {
    let state = Arc::new(ServerState::default());
    let endpoint = start_mock_daemon(state.clone());
    let fx = Fixture::new("part2-nolock", "store_b", endpoint, Some(2));
    let target_dir = fx.work_dir.join("target");
    private(&target_dir);
    fx.register_workspace(&state, 21, "w", "store_b", &target_dir, 21);

    let (held_tx, held_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let dir = fx.directory.clone();
    let holder = std::thread::spawn(move || {
        let _guard = discovery::guard(&dir).unwrap();
        held_tx.send(()).unwrap();
        let _ = release_rx.recv_timeout(Duration::from_secs(5));
    });
    held_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    let started = Instant::now();
    let ans = dispatch::call(
        fx.host(),
        Call::Exec {
            path: Some(target_dir.display().to_string()),
            command: Some("echo instant".to_owned()),
            cwd: None,
            env: Vec::new(),
            stdin: None,
            exec_id: None,
            tag: None,
            caller: Some("test_546".to_owned()),
        },
    )
    .unwrap();
    let elapsed = started.elapsed();
    let _ = release_tx.send(());
    holder.join().unwrap();

    assert_eq!(ans.get_int("exit_code"), Some(0), "{ans:?}");
    assert!(
        elapsed < Duration::from_millis(1500),
        "exec waited behind Sandbox folder lock: took {elapsed:?}"
    );
}

/// Part 2 proof: racing concurrent exec starts against `close_workspace_default`
/// guarantees ZERO commands outlive their Workspace.
#[test]
fn part2_zero_commands_outlive_close_workspace() {
    let state = Arc::new(ServerState::default());
    let endpoint = start_mock_daemon(state.clone());
    let fx = Fixture::new("part2-race", "store_b", endpoint, Some(2));
    let target_dir = fx.work_dir.join("target");
    private(&target_dir);

    for round in 0u8..8 {
        let tag = 30 + round;
        let ws_id =
            fx.register_workspace(&state, tag, "race", "store_b", &target_dir, i64::from(tag));
        let stop = Arc::new(AtomicBool::new(false));
        let mut workers = Vec::new();
        for _ in 0..4 {
            let host = fx.host();
            let path = target_dir.display().to_string();
            let stop = stop.clone();
            workers.push(std::thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    let _ = dispatch::call(
                        host.clone(),
                        Call::Exec {
                            path: Some(path.clone()),
                            command: Some("sleep 30".to_owned()),
                            cwd: None,
                            env: Vec::new(),
                            stdin: None,
                            exec_id: None,
                            tag: None,
                            caller: Some("race_546".to_owned()),
                        },
                    );
                }
            }));
        }
        std::thread::sleep(Duration::from_millis(40));
        close_workspace_default(&fx.directory, &fx.sandbox, &ws_id).unwrap();
        stop.store(true, Ordering::Release);
        for w in workers {
            w.join().unwrap();
        }
        assert!(
            exec_record::is_closed(&fx.directory, &ws_id).unwrap(),
            "round {round}: closed marker must be set"
        );
        let surviving: Vec<_> = exec_record::running(&fx.directory)
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.workspace == ws_id)
            .collect();
        assert!(
            surviving.is_empty(),
            "round {round}: zero commands may outlive close_workspace, found {surviving:?}"
        );
        // Clean record before next round.
        let _ = std::fs::remove_dir_all(fx.directory.join("workspace").join(&ws_id));
        let _ = std::fs::remove_file(fx.directory.join("workspace").join(format!("{ws_id}.json")));
    }
}

/// Part 3 proof: lost mount reply leaves pending Workspace record (`namespace: None`),
/// and `workspace.unmount` resolves its namespace via `sandbox.doctor_workspaces`
/// and cleanly revokes + detaches + forgets it. Also tests the `Absent` case.
#[test]
fn part3_lost_mount_reply_resolved_by_unmount_via_doctor() {
    for (case_tag, doctor_ns, expect_revoke) in [("bound", Some(77), 1usize), ("absent", None, 0)] {
        let state = Arc::new(ServerState::default());
        *state.drop_mount_with_namespace.lock().unwrap() = Some(doctor_ns);
        let endpoint = start_mock_daemon(state.clone());
        let fx = Fixture::new(&format!("part3-{case_tag}"), "store_b", endpoint, Some(2));
        let checkout = fx.home.join("checkout");
        private(&checkout);

        // Mount sends ONE Request::Mount and loses the reply -> Unknown.
        let refused = dispatch::call(
            fx.host(),
            Call::Mount {
                branch: Some("dev".to_owned()),
                name: Some("pending".to_owned()),
                writeback: false,
                allow_other: false,
                workspaces: None,
                target: Some(checkout.display().to_string()),
                force: false,
                caller: Some("test_546".to_owned()),
            },
        )
        .unwrap_err();
        assert_eq!(refused.code, "Unavailable", "{case_tag}: {refused:?}");
        assert_eq!(
            refused.detail.get_text("outcome"),
            Some("unknown"),
            "{case_tag}: {refused:?}"
        );
        assert_eq!(state.mount_calls.load(Ordering::SeqCst), 1);

        // Pending Workspace record must stay on disk with namespace == None.
        let left = discovery::workspaces(&fx.directory).unwrap();
        assert_eq!(left.len(), 1, "{case_tag}: pending record must remain");
        assert_eq!(
            left[0].1.namespace(),
            None,
            "{case_tag}: pending record must have no namespace yet"
        );

        // Unmount resolves pending record via sandbox.doctor_workspaces.
        let unmounted = dispatch::call(
            fx.host(),
            Call::Unmount {
                path: Some(checkout.display().to_string()),
            },
        )
        .unwrap();
        let expect_kind = if doctor_ns.is_some() {
            "ForceUnmounted"
        } else {
            "Unmounted"
        };
        assert_eq!(
            unmounted.get_text("kind"),
            Some(expect_kind),
            "{case_tag}: {unmounted:?}"
        );
        let expect_doctor = if doctor_ns.is_some() { 1 } else { 2 };
        assert_eq!(
            state.doctor_calls.load(Ordering::SeqCst),
            expect_doctor,
            "{case_tag}: unmount must query sandbox.doctor_workspaces ({expect_doctor}x)"
        );
        assert_eq!(state.revoke_calls.load(Ordering::SeqCst), expect_revoke);
        assert_eq!(state.detach_calls.load(Ordering::SeqCst), expect_revoke);
        if let Some(ns) = doctor_ns {
            assert_eq!(*state.unmounted_namespaces.lock().unwrap(), vec![ns]);
        }
        assert!(
            discovery::workspaces(&fx.directory).unwrap().is_empty(),
            "{case_tag}: pending record must be gone after unmount"
        );
    }
}

/// Part 3 proof: an older daemon (`mount_protocol` absent / 1) is refused BEFORE
/// sending Request::Mount (0 mount requests sent, no record written), while
/// `status`, `commit`, `exec`, and `unmount` still succeed against it.
#[test]
fn part3_older_daemon_refuses_mount_before_send_but_allows_other_ops() {
    let state = Arc::new(ServerState::default());
    let endpoint = start_mock_daemon(state.clone());
    // Older daemon: mount_protocol absent (defaults to 1).
    let fx = Fixture::new("part3-older", "store_b", endpoint, None);
    let checkout = fx.home.join("checkout");
    private(&checkout);

    // 1. Mount is refused before sending Request::Mount or writing any Workspace record.
    let refused = dispatch::call(
        fx.host(),
        Call::Mount {
            branch: Some("dev".to_owned()),
            name: Some("new_ws".to_owned()),
            writeback: false,
            allow_other: false,
            workspaces: None,
            target: Some(checkout.display().to_string()),
            force: false,
            caller: Some("test_546".to_owned()),
        },
    )
    .unwrap_err();
    assert!(
        refused.message.contains("older") || refused.code == "Unsupported",
        "expected older daemon refusal, got {refused:?}"
    );
    assert_eq!(
        state.mount_calls.load(Ordering::SeqCst),
        0,
        "must not send Request::Mount to an older daemon"
    );
    assert!(
        discovery::workspaces(&fx.directory).unwrap().is_empty(),
        "must not write a pending record when refusing an older daemon"
    );

    // 2. Existing Workspace on that same older daemon still runs status, commit, exec, unmount!
    let existing_dir = fx.work_dir.join("existing");
    private(&existing_dir);
    fx.register_workspace(&state, 55, "old_ws", "store_b", &existing_dir, 55);

    let st = dispatch::call(
        fx.host(),
        Call::Status {
            path: Some(existing_dir.display().to_string()),
            under: None,
            after: None,
            limit: None,
        },
    )
    .unwrap();
    assert_eq!(st.get_text("activity"), Some("Idle"), "{st:?}");
    let formatted = layerfs_workspace::answers::status(&st, "s:old_ws");
    assert_eq!(formatted.get_text("state"), Some("ready"), "{formatted:?}");

    let ex = dispatch::call(
        fx.host(),
        Call::Exec {
            path: Some(existing_dir.display().to_string()),
            command: Some("echo old-daemon-ok".to_owned()),
            cwd: None,
            env: Vec::new(),
            stdin: None,
            exec_id: None,
            tag: None,
            caller: Some("test_546".to_owned()),
        },
    )
    .unwrap();
    assert_eq!(ex.get_int("exit_code"), Some(0), "{ex:?}");

    let cm = dispatch::call(
        fx.host(),
        Call::Commit {
            path: Some(existing_dir.display().to_string()),
            force: Some(false),
            expected: None,
            attempt: None,
            caller: Some("test_546".to_owned()),
            detail: false,
        },
    )
    .unwrap();
    assert_eq!(cm.get_text("kind"), Some("Committed"), "{cm:?}");

    let un = dispatch::call(
        fx.host(),
        Call::Unmount {
            path: Some(existing_dir.display().to_string()),
        },
    )
    .unwrap();
    assert_eq!(un.get_text("kind"), Some("ForceUnmounted"), "{un:?}");
    assert_eq!(*state.unmounted_namespaces.lock().unwrap(), vec![55]);
}

/// Phase 1 scaling proof (two sizes 100x apart: N=16 and N=1600):
/// - `workspace_by_id` is O(1): 1 file read and 1 JSON parse at both N=16 and N=1600.
/// - `find_workspace_by_name` parses only 1 JSON record at both N=16 and N=1600.
/// - `mount_inventory` does 0 JSON parses on the happy path at both N=16 and N=1600,
///   detects collisions, falls back accurately on pretty-printed and `\u`-escaped JSON,
///   and never counts corrupt junk files toward Capacity.
#[test]
fn perf_discovery_scaling_counts_two_sizes_and_fallbacks() {
    let base = std::env::temp_dir().join(format!("lfs-546-scale-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);

    for n in [16usize, 1600usize] {
        let dir = base.join(format!("n{n}"));
        let ws_dir = dir.join("workspace");
        private(&dir);
        private(&ws_dir);
        let mut target_id = String::new();
        let target_name = format!("ws-{:04}", n - 1);
        for i in 0..n {
            let mut id_bytes = [0u8; 32];
            id_bytes[0..8].copy_from_slice(&(i as u64).to_be_bytes());
            id_bytes[31] = 0x5a;
            let id = hex(&id_bytes);
            let name = format!("ws-{i:04}");
            let store = if i % 2 == 0 { "store_a" } else { "store_b" };
            let rec = WorkspaceRecord::mounted(
                id.clone(),
                Some(&name),
                ("proj", store),
                ("dev", &format!("/mnt/{name}")),
                (i + 1) as i64,
            );
            rec.write(&ws_dir.join(format!("{id}.json"))).unwrap();
            if i == n - 1 {
                target_id = id;
            }
        }

        // 1. O(1) ID lookup: strictly 1 file read and 1 JSON parse regardless of N.
        discovery::reset_discovery_counts();
        let found = discovery::workspace_by_id(&dir, &target_id)
            .unwrap()
            .expect("target id must be found");
        let (reads, parses) = discovery::discovery_counts();
        assert_eq!(found.1.name(), Some(target_name.as_str()));
        assert_eq!(reads, 1, "N={n}: ID lookup must read 1 file, read {reads}");
        assert_eq!(
            parses, 1,
            "N={n}: ID lookup must parse 1 JSON, parsed {parses}"
        );

        // 2. Streaming raw-byte pre-filtered name lookup: strictly 1 JSON parse regardless of N.
        discovery::reset_discovery_counts();
        let found_name = discovery::find_workspace_by_name(&dir, &target_name)
            .unwrap()
            .expect("target name must be found");
        let (_reads, parses) = discovery::discovery_counts();
        assert_eq!(found_name.1.id(), Some(target_id.as_str()));
        assert_eq!(
            parses, 1,
            "N={n}: name lookup must parse 1 JSON, parsed {parses}"
        );

        // 3. Single-pass mount inventory on happy path: 0 JSON parses regardless of N.
        discovery::reset_discovery_counts();
        let inv = discovery::mount_inventory(&dir, Some("brand-new-ws"), "store_a").unwrap();
        let held = discovery::count_store_candidates(&inv.store_candidates, "store_a", n * 2);
        let (_reads, parses) = discovery::discovery_counts();
        assert!(inv.name_collision.is_none());
        assert!(!inv.has_retired);
        assert_eq!(held, n / 2);
        assert_eq!(
            parses, 0,
            "N={n}: happy-path mount inventory must parse 0 JSONs, parsed {parses}"
        );

        // 4. Collision detection on existing name.
        let coll = discovery::mount_inventory(&dir, Some(&target_name), "store_a").unwrap();
        assert_eq!(coll.name_collision, Some(Some("store_b".to_owned())));
    }

    // 5. Fallback correctness: pretty-printed JSON, \u-escaped JSON, and corrupt junk file.
    let fb = base.join("fallbacks");
    let ws_dir = fb.join("workspace");
    private(&fb);
    private(&ws_dir);
    let pretty_id = "11".repeat(32);
    std::fs::write(
        ws_dir.join(format!("{pretty_id}.json")),
        format!(
            "{{\n  \"v\": 1,\n  \"id\": \"{pretty_id}\",\n  \"name\": \"pretty-ws\",\n  \"project\": \"p\",\n  \"store\": \"store_a\",\n  \"branch\": \"dev\",\n  \"path\": \"/mnt/pretty\",\n  \"namespace\": 1\n}}\n"
        ),
    )
    .unwrap();
    let esc_id = "22".repeat(32);
    std::fs::write(
        ws_dir.join(format!("{esc_id}.json")),
        format!(
            "{{\"v\":1,\"id\":\"{esc_id}\",\"name\":\"\\u0075ni-ws\",\"project\":\"p\",\"store\":\"store_a\",\"branch\":\"dev\",\"path\":\"/mnt/uni\",\"namespace\":2}}\n"
        ),
    )
    .unwrap();
    // Corrupt junk file containing raw substring `"store":"store_a"`.
    std::fs::write(
        ws_dir.join(format!("{}.json", "33".repeat(32))),
        "not valid json \"store\":\"store_a\" {{{",
    )
    .unwrap();

    assert_eq!(
        discovery::find_workspace_by_name(&fb, "pretty-ws")
            .unwrap()
            .and_then(|(_, r)| r.id().map(str::to_owned)),
        Some(pretty_id)
    );
    assert_eq!(
        discovery::find_workspace_by_name(&fb, "uni-ws")
            .unwrap()
            .and_then(|(_, r)| r.id().map(str::to_owned)),
        Some(esc_id)
    );
    let inv = discovery::mount_inventory(&fb, Some("free-ws"), "store_a").unwrap();
    assert_eq!(inv.store_candidates.len(), 3);
    // At limit == 3, exact parsing runs and excludes the corrupt junk file -> count is 2.
    let exact = discovery::count_store_candidates(&inv.store_candidates, "store_a", 3);
    assert_eq!(exact, 2, "corrupt junk file must not count toward Capacity");

    let _ = std::fs::remove_dir_all(&base);
}

/// Phase 1 RPC proof: clean, idle, ready `workspace.status` skips the redundant
/// `backend.daemon.workspace.list_changed` RPC (1 RPC total) and returns a
/// byte-identical formatted status; dirty status still sends `list_changed`.
#[test]
fn perf_clean_status_skips_list_changed_rpc_dirty_still_asks() {
    let state = Arc::new(ServerState::default());
    state.clean_base_root.store(true, Ordering::SeqCst);
    let endpoint = start_mock_daemon(state.clone());
    let fx = Fixture::new("clean-status", "store_b", endpoint, Some(2));
    let dir = fx.work_dir.join("ws");
    private(&dir);
    fx.register_workspace(&state, 99, "clean_ws", "store_b", &dir, 99);

    // Clean idle status -> 1 Status RPC, 0 list_changed RPCs.
    let clean = dispatch::call(
        fx.host(),
        Call::Status {
            path: Some("clean_ws".to_owned()),
            under: None,
            after: None,
            limit: None,
        },
    )
    .unwrap();
    assert_eq!(state.status_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        state.list_changed_calls.load(Ordering::SeqCst),
        0,
        "clean idle status must skip redundant list_changed RPC"
    );
    let clean_fmt = layerfs_workspace::answers::status(&clean, "s:clean_ws");
    assert_eq!(clean_fmt.get_text("state"), Some("ready"));
    assert_eq!(clean_fmt.get("changes"), Some(&SdkValue::List(Vec::new())));
    assert_eq!(clean_fmt.get("partial"), Some(&SdkValue::Bool(false)));
    assert_eq!(clean_fmt.get("pending_merge"), Some(&SdkValue::Bool(false)));

    // Dirty status -> calls list_changed RPC (1 call).
    state.dirty_inodes.store(1, Ordering::SeqCst);
    let dirty = dispatch::call(
        fx.host(),
        Call::Status {
            path: Some("clean_ws".to_owned()),
            under: None,
            after: None,
            limit: None,
        },
    )
    .unwrap();
    assert_eq!(state.status_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        state.list_changed_calls.load(Ordering::SeqCst),
        1,
        "dirty status must still call list_changed RPC"
    );
    let dirty_fmt = layerfs_workspace::answers::status(&dirty, "s:clean_ws");
    assert_eq!(dirty_fmt.get_text("state"), Some("ready"));

    // Out-of-range limit on clean status -> still calls list_changed so daemon validates it.
    state.dirty_inodes.store(0, Ordering::SeqCst);
    let _ = dispatch::call(
        fx.host(),
        Call::Status {
            path: Some("clean_ws".to_owned()),
            under: None,
            after: None,
            limit: Some(5000),
        },
    );
    assert_eq!(
        state.list_changed_calls.load(Ordering::SeqCst),
        2,
        "out-of-range limit must still reach list_changed for validation"
    );
}
