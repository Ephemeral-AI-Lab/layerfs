//! Proof tests for Ephemeral-AI-Lab/layerfs-project#546:
//! - Part 1: exec, cancel, commit open no Store; status reads only its own
//!   Store (branch_moved: null when unreadable); 16 Workspaces send 1 Status
//!   RPC; commit --expected full 66-hex id skips Store and checks once in
//!   daemon; broken/locked Store A never blocks Store B.
//! - Part 2: exec does not wait behind the Sandbox folder lock held by a
//!   stalled mount; racing exec against a close leaves zero surviving commands.
//! - Part 3: single Request::Mount (no Attach/ReleaseUnattached); lost mount
//!   reply leaves pending Workspace record resolved via sandbox.doctor_workspaces
//!   on unmount; older Mount format with compatible control refuses Mount before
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
use layerfs_sandbox::exec::settle::cancel_all;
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
    last_expected: Mutex<Option<Option<NodeId>>>,
    /// When set, Request::Mount records the workspace with this namespace and drops the connection.
    drop_mount_with_namespace: Mutex<Option<Option<i64>>>,
    /// If true, the next Request::Mount is refused `Unknown`, and its
    /// connection ended after that answer, as the daemon does.
    refuse_mount_unknown: AtomicBool,
    /// The folder the last Request::Mount asked for in the mount home.
    mount_folder: Mutex<Option<String>>,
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
    let mut last = false;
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
            Request::Mount {
                workspace, options, ..
            } => {
                *state.mount_folder.lock().unwrap() = options.name;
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
                last = state.refuse_mount_unknown.swap(false, Ordering::SeqCst);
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
                Reply::Status(Box::new(WorkspaceStatus {
                    token,
                    binding,
                    activity: Activity::Idle,
                    published: None,
                    local: Some(LocalObservation {
                        base_root: [7; 32],
                        dirty_inodes: 0,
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
                    ("total", SdkValue::Int(list.len() as i64)),
                    ("workspaces", SdkValue::List(list)),
                ]))
            }
            Request::EndSession => Reply::SessionEnded,
            other => {
                eprintln!("MOCK UNHANDLED REQUEST: {other:?}");
                break;
            }
        };
        let reply = match last {
            true => Reply::Refused(ControlRefusal {
                code: ControlCode::Unknown,
                phase: "attach:mount".to_owned(),
                moved: None,
                published: None,
                detail: "the mount it left remains".to_owned(),
            }),
            false => reply,
        };
        let answer = Answer { id: call.id, reply }.encode().unwrap();
        if channel.send.send(&answer).is_err() || last {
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
        let home = home.canonicalize().unwrap();
        layerfs_home::disk::ensure(&home).unwrap();
        let local_host = layerfs_sandbox::lifecycle::force_remove::local_host(&home, &sandbox);
        let name =
            layerfs_sandbox::lifecycle::serve::sandbox_name(local_host.unwrap().deploy(), &sandbox)
                .unwrap();
        let directory = paths::sandbox_dir(&home, &sandbox);
        let daemon = discovery::daemon_dir(&directory, store);
        let run = paths::run_root(&home).join(&name);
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
            name: name.clone(),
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
        let meta = std::fs::metadata(&work_dir).unwrap();
        use std::os::unix::fs::MetadataExt;
        SANDBOXES.lock().unwrap().insert(
            (directory.clone(), store.to_owned()),
            Arc::new(SandboxState {
                id: sandbox.clone(),
                store: store.to_owned(),
                name,
                directory: directory.clone(),
                runtime: Some(runtime),
                daemon: None,
                workspaces: 32,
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

    // A fresh fork's head is the Layer it was forked at, sent as it is too.
    let layer = LayerId::from_bytes([0x32; 33]).unwrap();
    let refused = dispatch::call(
        fx.host(),
        Call::Commit {
            path: Some(target_dir.display().to_string()),
            force: Some(false),
            expected: Some(hex(layer.as_slice())),
            attempt: None,
            caller: None,
            detail: false,
        },
    );
    assert_eq!(refused.unwrap_err().code, "Conflict");
    assert_eq!(
        *state.last_expected.lock().unwrap(),
        Some(Some(NodeId::Layer(layer)))
    );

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

/// Part 2 proof: racing concurrent exec starts against `settle::cancel_all`
/// guarantees ZERO commands outlive their Workspace.
#[test]
fn part2_zero_commands_outlive_a_close() {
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
        cancel_all(&fx.directory, Some(&ws_id)).unwrap();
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
            "round {round}: zero commands may outlive a close, found {surviving:?}"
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
        assert_eq!(
            state.doctor_calls.load(Ordering::SeqCst),
            1,
            "{case_tag}: unmount must query sandbox.doctor_workspaces once"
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

/// A mount given no name is recorded, before its request is sent, at the
/// folder the request names: with the answer lost, whatever cleans up looks
/// where the daemon mounted it.
#[test]
fn part3_lost_mount_without_a_name_is_recorded_where_it_mounts() {
    let state = Arc::new(ServerState::default());
    *state.drop_mount_with_namespace.lock().unwrap() = Some(None);
    let endpoint = start_mock_daemon(state.clone());
    let fx = Fixture::new("part3-unnamed", "store_b", endpoint, Some(2));
    let refused = dispatch::call(
        fx.host(),
        Call::Mount {
            branch: Some("dev".to_owned()),
            name: None,
            writeback: false,
            allow_other: false,
            workspaces: None,
            target: None,
            force: false,
            caller: None,
        },
    )
    .unwrap_err();
    assert_eq!(refused.detail.get_text("outcome"), Some("unknown"));
    let left = discovery::workspaces(&fx.directory).unwrap();
    let folder = state.mount_folder.lock().unwrap().clone();
    let folder = folder.expect("the request names its folder");
    let point = fx.directory.join("workspaces").join(&folder);
    assert_eq!(left.len(), 1);
    assert_eq!((left[0].1.name(), left[0].1.path()), (None, point.to_str()));
    assert!(left[0].1.id().unwrap().starts_with(&folder));
}

/// A mount refused `Unknown` keeps its record for an unmount, and the daemon
/// ends that connection after the answer: the next call of this process does
/// not go out on it.
#[test]
fn part3_a_mount_refused_unknown_leaves_the_next_call_a_live_connection() {
    let state = Arc::new(ServerState::default());
    let endpoint = start_mock_daemon(state.clone());
    let fx = Fixture::new("part3-unknown", "store_b", endpoint, Some(2));
    let mount = |name: &str| {
        let call = Call::Mount {
            branch: Some("dev".to_owned()),
            name: Some(name.to_owned()),
            writeback: false,
            allow_other: false,
            workspaces: None,
            target: None,
            force: false,
            caller: None,
        };
        dispatch::call(fx.host(), call)
    };
    state.refuse_mount_unknown.store(true, Ordering::SeqCst);
    let refused = mount("left").unwrap_err();
    assert_eq!(refused.code, "Unknown", "{refused:?}");
    let left = discovery::workspaces(&fx.directory).unwrap();
    assert_eq!((left.len(), left[0].1.name()), (1, Some("left")));
    let next = refused.detail.get("next").expect("what to unmount");
    assert_eq!(next.get_text("workspace"), left[0].1.id());
    mount("next").unwrap();
    assert_eq!(state.mount_calls.load(Ordering::SeqCst), 2);
}

/// Part 3 proof: with compatible control but an old Mount format (absent / 1),
/// the new Mount is refused BEFORE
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

    // 1. It holds a Workspace: Mount is refused before sending Request::Mount
    //    or writing any Workspace record.
    let existing_dir = fx.work_dir.join("existing");
    private(&existing_dir);
    fx.register_workspace(&state, 55, "old_ws", "store_b", &existing_dir, 55);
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
    assert_eq!(refused.code, "Unavailable", "{refused:?}");
    assert!(refused.detail.get_bool("older_daemon"), "{refused:?}");
    assert!(refused.message.contains("build that started the daemon"));
    assert!(refused.message.contains("loses their uncommitted changes"));
    assert_eq!(
        state.mount_calls.load(Ordering::SeqCst),
        0,
        "must not send Request::Mount to an older daemon"
    );
    assert_eq!(
        discovery::workspaces(&fx.directory).unwrap().len(),
        1,
        "must not write a pending record when refusing an older daemon"
    );

    // 2. Existing Workspace on that same older daemon still runs status, commit, exec, unmount!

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

/// Workspace lookup by id, name and path reads records as they are on disk:
/// pretty-printed, `\u`-escaped, and beside a file that is no record.
#[test]
fn a_record_is_found_however_its_json_is_written() {
    let base = std::env::temp_dir().join(format!("lfs-546-lookup-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let ws_dir = base.join("workspace");
    private(&base);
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
    let junk_id = "33".repeat(32);
    let junk = "not valid json \"store\":\"store_a\" {{{";
    std::fs::write(ws_dir.join(format!("{junk_id}.json")), junk).unwrap();

    for (id, name, path) in [
        (&pretty_id, "pretty-ws", "/mnt/pretty"),
        (&esc_id, "uni-ws", "/mnt/uni"),
    ] {
        for handle in [name, path] {
            let found = discovery::workspace_at(&base, handle).unwrap();
            assert_eq!(found.unwrap().id(), Some(id.as_str()), "{handle}");
        }
        let (_, found) = discovery::workspace_by_id(&base, id).unwrap().unwrap();
        assert_eq!(found.name(), Some(name));
    }
    assert!(discovery::workspace_by_id(&base, &junk_id)
        .unwrap()
        .is_none());
    // what is no record does not count toward Capacity
    assert_eq!(discovery::workspaces(&base).unwrap().len(), 2);
    let _ = std::fs::remove_dir_all(&base);
}

/// A command that runs in the Sandbox's runtime until something ends it.
struct Sleeping {
    stop: layerfs_sandbox::Stop,
    ended: std::sync::mpsc::Receiver<()>,
}

impl Sleeping {
    /// Whether it ends within a moment; ended here if not.
    fn ends(self) -> bool {
        let ended = self.ended.recv_timeout(Duration::from_secs(5)).is_ok();
        if !ended {
            self.kill();
        }
        ended
    }

    fn kill(self) {
        let layerfs_sandbox::Stop::Group { pgid, .. } = self.stop else {
            unreachable!("a command of a process Sandbox")
        };
        let mut kill = std::process::Command::new("/bin/kill");
        kill.args(["-9", &pgid.to_string()]).status().unwrap();
        self.ended.recv().unwrap();
    }
}

impl Fixture {
    /// Starts a command; one of Workspace `ws` is recorded as
    /// `workspace exec` records it.
    fn sleeping(&self, ws: Option<&str>) -> Sleeping {
        let runtime = ENVIRONMENTS.lock().unwrap()[&self.directory].clone();
        let running = ws.map(|ws| {
            let id = layerfs_sandbox::exec::id::ExecId::mint().unwrap();
            let record = exec_record::ExecRecord::new(&id, ws, ("/w", Some("w")));
            exec_record::Running::start(&self.directory, &self.sandbox, &record).unwrap()
        });
        let request = layerfs_sandbox::ExecRequest {
            identity: layerfs_sandbox::CommandIdentity {
                uid: layerfs_home::lock::flock::euid(),
                gid: layerfs_home::lock::flock::egid(),
            },
            arguments: vec!["/bin/sleep".to_owned(), "300".to_owned()],
            environment: Vec::new(),
            directory: "/".to_owned(),
            stdin: None,
        };
        let (started, stop) = std::sync::mpsc::channel();
        let (done, ended) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            #[allow(irrefutable_let_patterns)] // one runtime is built on some hosts
            let layerfs_sandbox::Sandbox::Process(process) = &*runtime
            else {
                unreachable!("the fixture's runtime")
            };
            let mut spawned = |stop: &layerfs_sandbox::Stop| {
                running.as_ref().map_or(Ok(()), |r| r.spawned(stop))?;
                started.send(stop.clone()).unwrap();
                Ok(())
            };
            let slot = layerfs_sandbox::runtime::stop::ExecSlot {
                workspace: "w",
                exec: "e",
                spawned: &mut spawned,
            };
            let (mut out, mut err) = (std::io::sink(), std::io::sink());
            let _ = process.run_in(&request, Some(slot), &mut out, &mut err);
            let _ = done.send(());
        });
        let stop = stop.recv().unwrap();
        Sleeping { stop, ended }
    }

    /// The Host of a call that ends this Sandbox or its daemon: the one whose
    /// deployment gives the recorded names.
    fn owner(&self) -> Host {
        let host = layerfs_sandbox::lifecycle::force_remove::local_host(&self.home, &self.sandbox);
        Host {
            store: self.store.clone(),
            ..host.unwrap()
        }
    }

    /// Records the daemon as the exact process of `command`, in a run folder
    /// of its own, which this returns.
    fn daemon_is(&self, command: &Sleeping, protocol: Option<i64>) -> PathBuf {
        let layerfs_sandbox::Stop::Group { leader, .. } = &command.stop else {
            unreachable!("a command of a process Sandbox")
        };
        let environment = discovery::started(&self.directory).unwrap().unwrap();
        let environment_run = Path::new(environment.directory().unwrap());
        let owner = self.directory.canonicalize().unwrap();
        let owner = owner.as_os_str().as_encoded_bytes();
        std::fs::write(environment_run.join("owner"), owner).unwrap();
        let run = environment_run.join("daemon").join(&self.store);
        std::fs::create_dir_all(&run).unwrap();
        let record = DaemonRecord::local(Local {
            platform: "test".to_owned(),
            name: environment.name().unwrap().to_owned(),
            container: "ab".repeat(32),
            runtime: "process",
            uid: layerfs_home::lock::flock::euid(),
            gid: layerfs_home::lock::flock::egid(),
            directory: run.display().to_string(),
            process: Some((
                leader.pid,
                leader.start,
                format!("{:032x}", leader.boot.unwrap()),
            )),
            port: Some(9),
            image: "local".to_owned(),
            labels: Vec::new(),
            network: None,
        });
        let record = record.of_store(&self.store, 32).to_record();
        let protocol = protocol.map_or(SdkValue::Null, SdkValue::Int);
        write_record(
            &discovery::daemon_dir(&self.directory, &self.store).join("record.json"),
            &layerfs_home::disk::with_field(record, "mount_protocol", protocol),
        )
        .unwrap();
        run
    }

    /// [`Self::daemon_is`] with a process that ended.
    fn daemon_ended(&self) -> PathBuf {
        let command = self.sleeping(None);
        let run = self.daemon_is(&command, Some(2));
        command.kill();
        run
    }
}

/// A plain removal looks for commands once, and one may start after that: the
/// removal itself ends whatever runs before it deletes the records that name
/// it. So does a reclaim, which looks for none.
#[test]
fn a_removed_sandbox_leaves_no_command_that_started_beside_the_removal() {
    use layerfs_sandbox::lifecycle::destroy::{destroy, Runtime};
    let state = Arc::new(ServerState::default());
    let endpoint = start_mock_daemon(state.clone());
    let fx = Fixture::new("removed", "store_b", endpoint, Some(2));
    fx.daemon_ended();
    let ws = fx.register_workspace(&state, 61, "w", "store_b", &fx.work_dir, 61);
    let command = fx.sleeping(Some(&ws));
    let done = destroy(&fx.owner(), &fx.directory, Runtime::Gone { stopped: false });
    assert!(command.ends(), "a command outlived its Sandbox");
    done.map(drop).unwrap();
    assert!(!fx.directory.exists());
}

/// A dead daemon is reclaimed even where nothing can be written, which its
/// reclaim may be what frees; a Workspace whose commands could not be stopped
/// keeps its record for the next one. A command it refuses meanwhile says why.
#[test]
fn a_dead_daemon_is_reclaimed_when_no_closed_mark_can_be_written() {
    use layerfs_sandbox::lifecycle::serve::reclaim_daemon;
    let state = Arc::new(ServerState::default());
    let endpoint = start_mock_daemon(state.clone());
    let fx = Fixture::new("unmarked", "store_b", endpoint, Some(2));
    let run = fx.daemon_ended();
    let ws = fx.register_workspace(&state, 62, "w", "store_b", &fx.work_dir, 62);
    let command = fx.sleeping(Some(&ws));
    // no mark can be made here: a folder stands where its file goes
    let mark = exec_record::closed_marker(&fx.directory, &ws);
    private(&mark);
    reclaim_daemon(&fx.owner(), "store_b").unwrap_err();
    assert!(!run.exists(), "the daemon's run folder is freed first");
    assert!(command.ends());
    let left = discovery::workspaces(&fx.directory).unwrap();
    assert_eq!(left.len(), 1, "it is not forgotten");
    let refused = dispatch::call(
        fx.host(),
        Call::Exec {
            path: Some(fx.work_dir.display().to_string()),
            command: Some("true".to_owned()),
            cwd: None,
            env: Vec::new(),
            stdin: None,
            exec_id: None,
            tag: None,
            caller: None,
        },
    )
    .unwrap_err();
    assert_eq!(refused.code, "NotMounted");
    let fix = format!("layerfs workspace unmount {}:w", fx.sandbox);
    assert!(refused.message.contains(&fix), "{refused:?}");
    std::fs::remove_dir(&mark).unwrap();
    reclaim_daemon(&fx.owner(), "store_b").unwrap();
    assert!(discovery::workspaces(&fx.directory).unwrap().is_empty());
}

/// A Workspace record whose id is damaged, or gone, does not keep a dead
/// daemon from being reclaimed: its commands are those of its file's name.
#[test]
fn a_dead_daemon_with_damaged_workspace_ids_is_reclaimed() {
    let state = Arc::new(ServerState::default());
    let endpoint = start_mock_daemon(state.clone());
    let fx = Fixture::new("damaged", "store_b", endpoint, Some(2));
    fx.daemon_ended();
    let damaged = [SdkValue::text("../../../outside"), SdkValue::Null];
    let commands = [63, 64].map(|tag| {
        let id = fx.register_workspace(&state, tag, "w", "store_b", &fx.work_dir, 63);
        let json = fx.directory.join("workspace").join(format!("{id}.json"));
        let record = layerfs_home::disk::read_record(&json).unwrap().unwrap();
        let id_now = damaged[usize::from(tag) - 63].clone();
        write_record(&json, &layerfs_home::disk::with_field(record, "id", id_now)).unwrap();
        fx.sleeping(Some(&id))
    });
    assert_eq!(discovery::workspaces(&fx.directory).unwrap().len(), 2);
    let done = layerfs_sandbox::lifecycle::serve::reclaim_daemon(&fx.owner(), "store_b");
    for command in commands {
        assert!(command.ends(), "a command outlived its Workspace");
    }
    done.unwrap();
    assert!(discovery::workspaces(&fx.directory).unwrap().is_empty());
    let daemon = discovery::daemon_record(&fx.directory, "store_b").unwrap();
    assert!(daemon.is_none(), "the daemon is forgotten");
    assert!(!fx.home.join("outside").exists());
}

/// An older daemon that says it holds no Workspace is ended for the mount,
/// as one with another login is; one that holds a Workspace no record names
/// is refused and left.
#[test]
fn part3_an_older_daemon_is_ended_only_when_it_holds_nothing() {
    use layerfs_sandbox::route::place::place;
    for held in [true, false] {
        let state = Arc::new(ServerState::default());
        if held {
            let mut entries = state.doctor_entries.lock().unwrap();
            entries.insert("ab".repeat(32), ("bound", Some(4)));
        }
        let endpoint = start_mock_daemon(state.clone());
        let fx = Fixture::new(&format!("part3-idle-{held}"), "store_b", endpoint, None);
        let daemon = fx.sleeping(None);
        fx.daemon_is(&daemon, None);
        let refused = place(&fx.owner(), 4, false).map(drop).unwrap_err();
        assert_eq!(refused.detail.get_bool("older_daemon"), held, "{refused:?}");
        let recorded = discovery::daemon_record(&fx.directory, "store_b").unwrap();
        assert_eq!(recorded.is_some(), held);
        assert_eq!(daemon.ends(), !held);
    }
}

/// A mount at a folder that a mount with a lost answer may hold is refused,
/// so two records never name one folder.
#[test]
fn part3_a_folder_of_an_unanswered_mount_takes_no_other() {
    let state = Arc::new(ServerState::default());
    *state.drop_mount_with_namespace.lock().unwrap() = Some(Some(77));
    let endpoint = start_mock_daemon(state.clone());
    let fx = Fixture::new("part3-folder", "store_b", endpoint, Some(2));
    let checkout = fx.home.join("checkout");
    private(&checkout);
    let mount = |name: &str| {
        let call = Call::Mount {
            branch: Some("dev".to_owned()),
            name: Some(name.to_owned()),
            writeback: false,
            allow_other: false,
            workspaces: None,
            target: Some(checkout.display().to_string()),
            force: false,
            caller: None,
        };
        dispatch::call(fx.host(), call).unwrap_err()
    };
    mount("lost");
    let refused = mount("next");
    assert_eq!(refused.code, "Busy", "{refused:?}");
    let fix = format!("layerfs workspace unmount {}:lost", fx.sandbox);
    assert_eq!(refused.detail.get_text("fix"), Some(fix.as_str()));
    assert_eq!(state.mount_calls.load(Ordering::SeqCst), 1);
    assert_eq!(discovery::workspaces(&fx.directory).unwrap().len(), 1);
}

/// A name held by another Store's dead daemon is freed by the mount. That
/// Store is PostgreSQL and the call carries no URL of it, so what the daemon
/// left there goes back to the caller, also when the mount fails.
#[test]
fn a_mount_hands_back_what_another_stores_dead_daemon_left() {
    use layerfs_sandbox::lifecycle::mount_intents::HANDED;
    let state = Arc::new(ServerState::default());
    let endpoint = start_mock_daemon(state.clone());
    let mut fx = Fixture::new("handed", "store_b", endpoint, Some(2));
    layerfs_store::admin::record::store::StoreRecord::from_record(
        "pg",
        SdkValue::map([
            ("v", SdkValue::Int(1)),
            ("name", SdkValue::text("pg")),
            ("kind", SdkValue::text("postgresql")),
            ("url", SdkValue::text("postgresql://a@db.invalid/db")),
        ]),
    )
    .write(&fx.home)
    .unwrap();
    for (round, fails) in [(1, false), (2, true)] {
        fx.store = "pg".to_owned();
        private(&discovery::daemon_dir(&fx.directory, "pg"));
        fx.daemon_ended();
        let gone = fx.register_workspace(&state, 70 + round, "w", "pg", &fx.work_dir, 1);
        fx.store = "store_b".to_owned();
        if fails {
            *state.drop_mount_with_namespace.lock().unwrap() = Some(None);
        }
        let answer = dispatch::call(
            Host {
                deploy: fx.owner().deploy,
                ..fx.host()
            },
            Call::Mount {
                branch: Some("dev".to_owned()),
                name: Some("w".to_owned()),
                writeback: false,
                allow_other: false,
                workspaces: None,
                target: None,
                force: false,
                caller: None,
            },
        );
        let shown = match answer {
            Ok(value) if !fails => value,
            Err(refusal) if fails => refusal.detail,
            other => panic!("{other:?}"),
        };
        let Some(SdkValue::List(items)) = shown.get(HANDED) else {
            panic!("nothing was handed back: {shown:?}");
        };
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].get_text("store"), Some("pg"));
        assert_eq!(items[0].get_text("workspace"), Some(gone.as_str()));
        // the name is free for the next round
        for (json, _) in discovery::workspaces(&fx.directory).unwrap() {
            std::fs::remove_file(json).unwrap();
        }
    }
}
