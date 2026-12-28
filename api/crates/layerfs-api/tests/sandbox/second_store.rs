//! A Workspace on a Sandbox's second Store (#1666). A Workspace call holds
//! the Sandbox's first Store only; its status reads the Branch head from
//! the Workspace's own Store, and its Commit with `expected` resolves the
//! id and checks the head there, as on the first. A Workspace on a
//! PostgreSQL Store, which opens no Store service here (#65), commits with
//! `expected` too.
//!
//! Nothing runs: one stand-in daemon per Store answers Hello, the mount,
//! Status and the changed-path read; it records each Commit's `expected`
//! and refuses the Commit, so nothing is published. A Store the call does
//! not hold is read under its lease, which nothing keeps after the read.
use layerfs_content::ObjectId;
use layerfs_history::{
    BranchId, BranchRecord, BranchSnapshot, HistoryName, LayerId, LayerStackId, NodeId,
};
use layerfs_home::disk::{paths, write_record};
use layerfs_home::secret::keys;
use layerfs_protocol::daemon::{
    Activity, Answer, Call as ControlCall, DaemonBuild, DaemonPhase, DaemonStatus,
    LocalObservation, MountReceipt, ReadyMount, Reply, Request, WorkspaceStatus, WorkspaceToken,
};
use layerfs_protocol::duplex;
use layerfs_protocol::sdk::{unhex, SdkRefusal, SdkValue};
use layerfs_sandbox::lifecycle::registry::{SandboxState, ENVIRONMENTS, SANDBOXES};
use layerfs_sandbox::record::{discovery, DaemonRecord, Local};
use layerfs_sandbox::route::daemon::channel::operator::CHANGED;
use layerfs_sandbox::route::daemon::channel::pool::{Controls, Dial};
use layerfs_sandbox::route::machine::{Call, Host, Message};
use layerfs_sandbox::{ContainerId, LocalRecord, ProcessProvider, SandboxRecord};
use layerfs_store::admin::record::store::StoreRecord;
use layerfs_workspace::route::dispatch;
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const CLIENT_PRIVATE: [u8; 32] = [2; 32];
const DAEMON_PRIVATE: [u8; 32] = [1; 32];
const DAEMON_INSTANCE: [u8; 32] = [3; 32];
/// How long a stand-in waits for a call.
const SOON: Duration = Duration::from_secs(10);

fn t(text: &str) -> SdkValue {
    SdkValue::text(text)
}

fn ok(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> SdkValue {
    let args = SdkValue::Map(
        (args.iter())
            .map(|(name, value)| ((*name).to_owned(), value.clone()))
            .collect(),
    );
    let root = Some(crate::root::root_of(home));
    layerfs_api::call(root, name, args, &mut |_| {}).unwrap_or_else(|e| panic!("{name}: {e:?}"))
}

/// A stand-in daemon of one Store: the binding it gives its mounts, and the
/// `expected` of each Commit sent to it.
struct StandIn {
    binding: BranchSnapshot,
    commits: Mutex<Vec<Option<NodeId>>>,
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

/// Shuts its connection when dropped, however its handler ends (an
/// unexpected request, a panic): the client then reads an end at once,
/// whatever other descriptor of the socket is still open.
struct Ends(TcpStream);

impl Drop for Ends {
    fn drop(&mut self) {
        let _ = self.0.shutdown(Shutdown::Both);
    }
}

/// One connection, until the far side closes it.
fn serve(stream: TcpStream, stand_in: &StandIn) {
    let _ends = stream.try_clone().map(Ends);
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
            Request::MountNamedPlaced { workspace, .. } => Reply::Bound {
                token: WorkspaceToken {
                    workspace,
                    namespace: NAMESPACE.fetch_add(1, Ordering::SeqCst),
                },
                binding: stand_in.binding.clone(),
            },
            Request::AttachNamed { token, .. } | Request::AttachWith { token, .. } => {
                Reply::Ready(Box::new(ready(token)))
            }
            Request::Status(token) => Reply::Status(Box::new(WorkspaceStatus {
                token,
                binding: stand_in.binding.clone(),
                activity: Activity::Idle,
                epoch: 0,
                epoch_saturated: false,
                published: None,
                local: Some(LocalObservation {
                    revision: 1,
                    active: 1,
                    captured: None,
                    captured_revision: None,
                    base_root: *stand_in.binding.effective_root.as_bytes(),
                    dirty_inodes: 0,
                    dirty_directory_entries: 0,
                    closed: false,
                    base_readers: 0,
                }),
                local_failure: None,
                kernel: None,
            })),
            Request::Sdk(asked) if asked.method == CHANGED => Reply::Sdk(SdkValue::map([
                ("entries", SdkValue::List(Vec::new())),
                ("partial", SdkValue::Bool(false)),
                ("next", SdkValue::Null),
            ])),
            Request::Commit(control) => {
                stand_in.commits.lock().unwrap().push(control.expected);
                Reply::SdkRefused(SdkRefusal {
                    code: "Failed".into(),
                    message: "the stand-in commits nothing".into(),
                    detail: SdkValue::Null,
                })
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

/// A stand-in daemon listening on a loopback port of its own. Dropping it
/// stops its accept loop, which polls (it never blocks on a connection
/// that may not come), shuts the connections it serves and joins every
/// thread it started, so none outlives the test; a thread that panicked
/// fails the test, unless it is failing already.
struct Listening {
    stand_in: Arc<StandIn>,
    endpoint: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Listening {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let joined = self.thread.take().map(std::thread::JoinHandle::join);
        if let Some(Err(panic)) = joined {
            if !std::thread::panicking() {
                std::panic::resume_unwind(panic);
            }
        }
    }
}

/// How often the accept loop looks for a connection and for its stop.
const POLL: Duration = Duration::from_millis(5);

/// A stand-in daemon binding Branch `name` (`id`, forked at `base`).
fn stand_in(id: BranchId, base: LayerId, name: &str) -> Listening {
    let root = ObjectId::for_bytes(b"a mount's root");
    let stand_in = Arc::new(StandIn {
        binding: BranchSnapshot {
            branch: BranchRecord {
                forked_from: None,
                id,
                stack: LayerStackId::from_authority([2; 16]),
                name: HistoryName::new(name).unwrap(),
                base_layer: base,
                head_commit: None,
            },
            head_root: Some(root),
            base_root: root,
            effective_root: root,
            scope: ObjectId::for_bytes(b"scope"),
            profile: layerfs_content::filesystem::profile_id(),
        },
        commits: Mutex::new(Vec::new()),
    });
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = listener.local_addr().unwrap();
    let (serving, stop) = (stand_in.clone(), Arc::new(AtomicBool::new(false)));
    let stopped = stop.clone();
    let thread = std::thread::spawn(move || {
        let mut served = Vec::new();
        while !stopped.load(Ordering::SeqCst) {
            let stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(POLL);
                    continue;
                }
                Err(error) => panic!("the stand-in's accept: {error}"),
            };
            stream.set_nonblocking(false).unwrap();
            // kept only to shut the connection at the stop
            let end = Ends(stream.try_clone().unwrap());
            let serving = serving.clone();
            served.push((end, std::thread::spawn(move || serve(stream, &serving))));
        }
        let mut failed = None;
        for (end, thread) in served {
            drop(end);
            failed = failed.or(thread.join().err());
        }
        if let Some(panic) = failed {
            std::panic::resume_unwind(panic);
        }
    });
    Listening {
        stand_in,
        endpoint,
        stop,
        thread: Some(thread),
    }
}

fn private(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// A process daemon record of Sandbox `s1`.
fn local(run: &Path) -> DaemonRecord {
    DaemonRecord::local(Local {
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
    })
}

/// The records a running Sandbox `s1` leaves in `home`: its folder and its
/// environment, and one daemon of each Store in `daemons` on its endpoint,
/// held in this process's registry as a call reaches it. Its folder.
fn sandbox(home: &Path, daemons: &[(&str, SocketAddr)]) -> PathBuf {
    let directory = paths::sandbox_dir(home, "s1");
    let run = home.join("run");
    for path in [&directory, &directory.join("daemon"), &run] {
        private(path);
    }
    private(&directory.join("workspace"));
    for (store, endpoint) in daemons {
        let daemon = discovery::daemon_dir(&directory, store);
        private(&daemon);
        let peer = duplex::public_key(&DAEMON_PRIVATE).unwrap();
        let saved = SdkValue::map([
            ("endpoint", t(&endpoint.to_string())),
            ("secret", SdkValue::Bytes(CLIENT_PRIVATE.to_vec())),
            ("peer", SdkValue::Bytes(peer.to_vec())),
            ("instance", SdkValue::Bytes(DAEMON_INSTANCE.to_vec())),
        ]);
        keys::save_daemon_keys(&daemon, &saved).unwrap();
        let record = local(&run).of_store(store, 2).to_record();
        write_record(&daemon.join("record.json"), &record).unwrap();
        let reopened = LocalRecord {
            name: "layerfs-00000000-s1".to_owned(),
            pid: std::process::id(),
            start_time: 1,
            boot: None,
            port: endpoint.port(),
            labels: Vec::new(),
        };
        let root = home.join(format!("daemons-{store}"));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        let provider = ProcessProvider::new(root).unwrap();
        let id = ContainerId::parse(&"ab".repeat(32)).unwrap();
        let process = provider
            .reopen(id, &SandboxRecord::Local(reopened))
            .unwrap();
        let dial = Dial {
            endpoint: *endpoint,
            secret: CLIENT_PRIVATE,
            peer,
            instance: DAEMON_INSTANCE,
        };
        SANDBOXES.lock().unwrap().insert(
            (directory.clone(), (*store).to_owned()),
            Arc::new(SandboxState {
                id: "s1".to_owned(),
                store: (*store).to_owned(),
                name: "layerfs-00000000-s1".to_owned(),
                directory: directory.clone(),
                runtime: None,
                daemon: Some(Box::new(layerfs_sandbox::Daemon::Process(process))),
                workspaces: 4,
                identity: layerfs_sandbox::CommandIdentity {
                    uid: 1000,
                    gid: 1000,
                },
                controls: Controls::new(dial.open().unwrap(), dial),
                mounts: Default::default(),
            }),
        );
    }
    write_record(
        &directory.join("record.json"),
        &SdkValue::map([
            ("layout", SdkValue::Int(4)),
            ("name", t("s1")),
            ("id", t("s1")),
            ("environment", local(&run).to_record()),
            ("daemons", SdkValue::List(Vec::new())),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
        ]),
    )
    .unwrap();
    let environment = layerfs_sandbox::backend::process::Sandbox::reopen_environment(
        run,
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

/// Forgets what [`sandbox`] put in this process's registry.
fn release(directory: &Path, stores: &[&str]) {
    let mut sandboxes = SANDBOXES.lock().unwrap();
    for store in stores {
        sandboxes.remove(&(directory.to_owned(), (*store).to_owned()));
    }
    drop(sandboxes);
    ENVIRONMENTS.lock().unwrap().remove(directory);
}

/// A call on Sandbox `s1` naming Store `store` and its project `project`,
/// its record (and, for a PostgreSQL Store, its server) as a call sends
/// it, the Sandbox's other Stores beside it.
fn host(home: &Path, (store, project): (&str, &str), others: &[&str]) -> Host {
    let record = StoreRecord::read(home, store).unwrap().unwrap();
    let postgresql = match record.kind() {
        Ok(layerfs_protocol::StoreKind::Postgresql) => {
            let machine = layerfs_home::names::HOST_MACHINE;
            let send = layerfs_sandbox::route::machine::send::reached;
            Some(send(home, machine, &record).unwrap().0)
        }
        _ => None,
    };
    let store_path = match postgresql {
        Some(_) => record.postgresql_key(home, store),
        None => paths::store_file(home, store),
    };
    let store_path = Some(store_path.display().to_string());
    let others = (others.iter())
        .map(|other| {
            let record = StoreRecord::read(home, other).unwrap().unwrap();
            ((*other).to_owned(), record, None)
        })
        .collect();
    Host {
        home: home.to_owned(),
        store: store.to_owned(),
        project: project.to_owned(),
        sandbox: Some("s1".to_owned()),
        store_record: Some(record),
        store_path,
        deploy: None,
        postgresql,
        message: Message::Absent,
        started: None,
        reach_hint: None,
        others,
    }
}

/// Branch `dev` of project `project` (`<store>/<name>`), forked from main:
/// its id and the Layer it was forked at (its head, as `branch get` answers
/// it), read with `host`'s Store open only for that.
fn forked(home: &Path, host: &Host, project: &str) -> (BranchId, String) {
    let fork = [
        ("project", t(project)),
        ("name", t("dev")),
        ("from", t("main")),
    ];
    ok(home, "branch.fork", &fork);
    let got = ok(
        home,
        "branch.get",
        &[("project", t(project)), ("branch", t("dev"))],
    );
    let layer = got.get_text("commit").unwrap().to_owned();
    let open = host.open_args();
    let id = layerfs_store::data::branch::branch_named(&open, &host.project, "dev").unwrap();
    (id, layer)
}

fn layer_id(text: &str) -> LayerId {
    LayerId::from_slice(&unhex(text).unwrap()).unwrap()
}

/// A file written on Branch `dev` of `project`: the Branch's new head.
fn moved(home: &Path, project: &str) -> String {
    let write = [
        ("project", t(project)),
        ("branch", t("dev")),
        ("path", t("/MOVED.md")),
        ("content", t("moved\n")),
        ("create", SdkValue::Bool(true)),
    ];
    ok(home, "file.write", &write);
    let got = ok(
        home,
        "branch.get",
        &[("project", t(project)), ("branch", t("dev"))],
    );
    got.get_text("commit").unwrap().to_owned()
}

fn mount(host: &Host, name: &str) {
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
    dispatch::call(host.clone(), call).unwrap();
}

/// `workspace.status` of Workspace `name` as `host` sends it: whether its
/// Branch moved (null when its head could not be read), its head, and
/// how long the call took.
fn status(host: &Host, name: &str) -> (SdkValue, SdkValue, Duration) {
    let call = Call::Status {
        path: Some(name.to_owned()),
        under: None,
        after: None,
        limit: None,
    };
    let started = Instant::now();
    let answer = dispatch::call(host.clone(), call).unwrap();
    let took = started.elapsed();
    let field = |name: &str| answer.get(name).cloned().unwrap_or_default();
    (field("headMovedSinceMount"), field("branchHead"), took)
}

fn commit(host: &Host, name: &str, expected: &str) -> SdkRefusal {
    let call = Call::Commit {
        path: Some(name.to_owned()),
        force: None,
        expected: Some(expected.to_owned()),
        caller: None,
        detail: false,
    };
    dispatch::call(host.clone(), call).unwrap_err()
}

/// The head that moved to `head` is `head`, given whole or as a prefix:
/// each Commit reaches the daemon expecting it, which refuses it here; a
/// stale `stale` is refused `Conflict` naming the head before any Commit
/// is sent.
fn expects(host: &Host, name: &str, stand_in: &StandIn, (head, stale): (&str, &str)) {
    let node = NodeId::from_slice(&unhex(head).unwrap()).unwrap();
    for given in [head, &head[..12]] {
        // the stand-in's refusal, which this build reads as an unknown outcome
        let refusal = commit(host, name, given);
        assert_eq!(refusal.code, "Unknown", "{given}: {refusal:?}");
    }
    assert_eq!(*stand_in.commits.lock().unwrap(), vec![Some(node); 2]);
    let refusal = commit(host, name, stale);
    assert_eq!(refusal.code, "Conflict", "{refusal:?}");
    let next = refusal
        .detail
        .get("next")
        .and_then(|next| next.get_text("commit"));
    assert_eq!(next, Some(head), "{refusal:?}");
    assert_eq!(stand_in.commits.lock().unwrap().len(), 2, "no Commit sent");
}

/// Whether this process holds a lease of Store `store` of `home`: its file.
fn leased(home: &Path, store: &str) -> bool {
    let lease = paths::lease_dir(home, store).join(std::process::id().to_string());
    lease.exists()
}

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lfs-second-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    private(&dir);
    dir
}

#[test]
fn a_workspace_on_the_sandbox_s_second_store_reads_and_checks_its_own_head() {
    let scratch = tempdir("sqlite");
    let (home, folder) = (scratch.join("home"), scratch.join("folder"));
    crate::root::made(&home);
    private(&folder);
    std::fs::write(folder.join("README.md"), "two stores\n").unwrap();
    let source = t(&folder.display().to_string());
    for (store, project) in [("one", "one/web"), ("two", "two/api")] {
        ok(&home, "store.create", &[("name", t(store))]);
        ok(
            &home,
            "project.init",
            &[("project", t(project)), ("folder", source.clone())],
        );
    }
    let first = host(&home, ("one", "web"), &["two"]);
    let second = first.select("two", "api").unwrap();
    let (one_id, one_layer) = forked(&home, &first, "one/web");
    let (two_id, two_layer) = forked(&home, &second, "two/api");
    let one_daemon = stand_in(one_id, layer_id(&one_layer), "dev");
    let two_daemon = stand_in(two_id, layer_id(&two_layer), "dev");
    let daemons = [("one", one_daemon.endpoint), ("two", two_daemon.endpoint)];
    let directory = sandbox(&home, &daemons);
    mount(&first, "ws-one");
    mount(&second, "ws-two");

    // what a Workspace call holds: the Sandbox's first Store only
    let close = layerfs_store::admin::open::close::close;
    let hold = |host: &Host| layerfs_store::admin::open::cache::hold(&host.open_args(), None);
    let alone = || {
        close(&paths::store_file(&home, "two")).unwrap();
        hold(&first).unwrap();
    };
    alone();
    for name in ["ws-one", "ws-two"] {
        let (moved, head, _) = status(&first, name);
        assert_eq!(moved, SdkValue::Bool(false), "{name}");
        assert_eq!(
            head,
            SdkValue::Null,
            "{name}: a fork with no Commit of its own"
        );
    }
    let one_head = moved(&home, "one/web");
    let two_head = moved(&home, "two/api");
    alone();
    let (moved_one, head_one, on_first) = status(&first, "ws-one");
    assert_eq!(moved_one, SdkValue::Bool(true));
    assert_eq!(head_one, t(&one_head));
    let (moved_two, head_two, on_second) = status(&first, "ws-two");
    assert_eq!(
        moved_two,
        SdkValue::Bool(true),
        "the second Store's head is read"
    );
    assert_eq!(head_two, t(&two_head));
    eprintln!(
        "status: first Store (held) {on_first:?}, second Store (opened and closed) {on_second:?}"
    );

    alone();
    let heads = (two_head.as_str(), two_layer.as_str());
    expects(&first, "ws-two", &two_daemon.stand_in, heads);
    // the reads took the second Store's lease and kept none
    assert!(!leased(&home, "two"), "no lease kept");
    // readers at once, each opening the Store or using a service another
    // opened: each reads the head under its own use of the lease, and the
    // last one leaves none
    let start = Arc::new(std::sync::Barrier::new(4));
    let readers: Vec<_> = (0..4)
        .map(|_| {
            let (open, start) = (second.open_args(), start.clone());
            std::thread::spawn(move || {
                start.wait();
                (0..25)
                    .map(|_| layerfs_store::data::branch::head(&open, two_id))
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    let want = Some(layerfs_history::CommitId::from_slice(&unhex(&two_head).unwrap()).unwrap());
    for reader in readers {
        for read in reader.join().unwrap() {
            assert_eq!(read.unwrap(), want);
        }
    }
    assert!(!leased(&home, "two"), "no lease kept after readers at once");
    // the lease is taken with the Store's record checked under its lock: a
    // Store whose record has gone (a `store remove` under way) is not read
    let record = paths::store_record(&home, "two");
    let aside = scratch.join("two-record.json");
    std::fs::rename(&record, &aside).unwrap();
    let refusal = commit(&first, "ws-two", &two_head);
    assert_eq!(refusal.code, "NoSuchStore", "{refusal:?}");
    let (moved, head, _) = status(&first, "ws-two");
    assert_eq!((moved, head), (SdkValue::Null, SdkValue::Null));
    std::fs::rename(&aside, &record).unwrap();
    assert!(!leased(&home, "two"), "no lease kept after a refused one");
    assert_eq!(two_daemon.stand_in.commits.lock().unwrap().len(), 2);
    release(&directory, &["one", "two"]);
    drop((one_daemon, two_daemon));
    close(&paths::store_file(&home, "one")).unwrap();
    close(&paths::store_file(&home, "two")).unwrap();
    std::fs::remove_dir_all(scratch).unwrap();
}

#[test]
fn a_workspace_on_a_postgresql_store_commits_with_expected() {
    let Ok(url) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return;
    };
    let database = crate::postgres_url::TestDatabase::create(&url, "second1666");
    let scratch = tempdir("postgresql");
    let (home, folder) = (scratch.join("home"), scratch.join("folder"));
    crate::root::made(&home);
    private(&folder);
    std::fs::write(folder.join("README.md"), "on postgresql\n").unwrap();
    let connect = [
        ("store", t("pg")),
        ("url", t(&database.pg.address)),
        ("user", t(&database.pg.user)),
        ("password", t(&database.pg.password)),
    ];
    ok(&home, "store.connect", &connect);
    let source = t(&folder.display().to_string());
    ok(
        &home,
        "project.init",
        &[("project", t("pg/api")), ("folder", source)],
    );
    let only = host(&home, ("pg", "api"), &[]);
    let (id, layer) = forked(&home, &only, "pg/api");
    let daemon = stand_in(id, layer_id(&layer), "dev");
    let directory = sandbox(&home, &[("pg", daemon.endpoint)]);
    mount(&only, "ws-pg");
    let head = moved(&home, "pg/api");
    // a Sandbox call on a PostgreSQL Store holds no Store service (#65):
    // the one the calls above left open here goes
    let key = only.store_path.as_deref().unwrap();
    layerfs_store::admin::open::close::close(Path::new(key)).unwrap();
    let (moved, branch_head, _) = status(&only, "ws-pg");
    assert_eq!((moved, branch_head), (SdkValue::Bool(true), t(&head)));
    expects(&only, "ws-pg", &daemon.stand_in, (&head, &layer));
    assert!(!leased(&home, "pg"), "no lease kept");
    release(&directory, &["pg"]);
    drop(daemon);
    // only this test's own: its Store's service and held read session
    layerfs_store::admin::open::close::close(Path::new(key)).unwrap();
    layerfs_store::backend::postgresql::reader::forget(Path::new(key));
    std::fs::remove_dir_all(scratch).unwrap();
}
