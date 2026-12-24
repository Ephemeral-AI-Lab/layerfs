//! `sandbox.get` takes no Store lease, opens no Store and writes no record
//! of a ready Sandbox (layerfs-project#181), on each side that runs its two
//! reads: this process for a `native` Sandbox, a machine's worker, and this
//! process again for a Sandbox whose daemon's port is forwarded here. Its
//! answer is the daemon's Workspace list, for 0, 1 and 4 Workspaces and
//! from a daemon that predates the Workspaces-only option, and its records
//! alone for a stopped machine. The one file a get that reached the daemon
//! writes is `observed.json` beside the record (call surface 2.0), which
//! these comparisons leave out.
//!
//! The fields of layerfs-project#178 ride the same reads and add none:
//! `workspace_capacity` (16, whatever the Sandbox's state), each Workspace's
//! `running` and `commands` (the commands another client started, from the
//! exec records on the side that keeps them, with their `tag` and
//! `program`; one that ended or whose owner is gone is not listed) and,
//! with `--with stats`, its `overlay_bytes` (the size of its overlay file
//! where that side has the run folder, by path alone; null for a forwarded
//! Sandbox).
//!
//! The fields of layerfs-project#164 ride them too, under `stats`: `daemon`
//! (`{ pid, started_at }` of the process the daemon record names) and
//! `usage` (the Sandbox's cgroup, null with `usage_reason` for a
//! host-process Sandbox), read on the side that runs the Sandbox; a
//! forwarded Sandbox's come from its machine's worker with its overlay
//! sizes, in the one inspect request.
//!
//! Nothing runs: a stand-in daemon answers the Workspace list and the
//! capacity model, and the worker is this build's own server on a scratch
//! root. Each home has a Store record and no Store file, so a get that
//! opened the Store would be refused. While a get runs, the test holds the
//! Store's lock and the Store's record carries a running `store.move`
//! intent, as a push does while it checks that the Store is idle.
//!
//! The tests that read a `native` Sandbox's record run on macOS only, as
//! that backend does: elsewhere such a record is refused, never reopened.
#![cfg(unix)]
// helpers of the macOS-only tests are idle elsewhere
#![cfg_attr(not(target_os = "macos"), allow(dead_code, unused_imports))]
use layerfs_api::home::{self, lease, paths, read_record, write_record};
use layerfs_protocol::daemon::{
    AdmissionModel, Answer, Call, CapacityModel, ControlCode, ControlRefusal, DaemonPhase,
    DaemonStatus, Reply, Request, RetainedModel, OPERATION,
};
use layerfs_protocol::duplex;
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::record::{DaemonRecord, Local, WorkspaceRecord};
use std::collections::BTreeMap;
use std::net::{SocketAddr, TcpListener};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const CLIENT_PRIVATE: [u8; 32] = [2; 32];
const DAEMON_PRIVATE: [u8; 32] = [1; 32];
const DAEMON_INSTANCE: [u8; 32] = [3; 32];

/// Names the homes of one test process apart.
static HOMES: AtomicUsize = AtomicUsize::new(0);

/// The turn of a test whose get makes an inspect request (a forwarded
/// Sandbox's): the two inspect permits are the process's, and a request
/// refused `Busy` would leave what it reads not observed.
static INSPECTS: Mutex<()> = Mutex::new(());

fn inspect_turn() -> std::sync::MutexGuard<'static, ()> {
    INSPECTS.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn tempdir(tag: &str) -> PathBuf {
    let sequence = HOMES.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("lfs-sgnl-{tag}-{}-{sequence}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

/// A record from `fields`, in order.
fn map(fields: &[(&str, SdkValue)]) -> SdkValue {
    SdkValue::Map(
        fields
            .iter()
            .map(|(name, value)| ((*name).to_owned(), value.clone()))
            .collect(),
    )
}

/// `sandbox.get` of Sandbox `s1`, on a thread of its own: an answer that
/// does not come within 20 s fails the test instead of hanging it (a get
/// that waited for the Store's lock would wait 120 s).
fn get(home: &Path) -> Result<SdkValue, (String, String)> {
    let home = home.to_owned();
    let (sender, answer) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let args = map(&[
            ("sandbox", t("s1")),
            ("detail", SdkValue::Bool(true)),
            ("with", SdkValue::List(vec![t("stats")])),
        ]);
        let got = layerfs_api::call(
            Some(crate::root::root_of(&home)),
            "sandbox.get",
            args,
            &mut |_| {},
        );
        let _ = sender.send(got.map_err(|r| (r.code, r.message)));
    });
    answer
        .recv_timeout(Duration::from_secs(20))
        .expect("sandbox.get did not answer within 20 s")
}

/// Workspace `n` as a daemon lists it (`operator::inspect`'s item).
fn item(n: i64) -> SdkValue {
    map(&[
        ("workspace", t(&format!("{n:064x}"))),
        ("namespace", SdkValue::Int(n)),
        ("branch", t(&format!("b{n}"))),
        ("base", SdkValue::Null),
        ("baseLayer", t(&format!("{:064x}", n + 100))),
        ("root", t(&format!("{:064x}", n + 200))),
        ("activity", t("idle")),
        ("mounted", SdkValue::Bool(true)),
        ("directory", t(&format!("/workspaces/{n}"))),
        ("headMovedSinceMount", SdkValue::Bool(false)),
        (
            "dirty",
            map(&[("inodes", SdkValue::Int(n)), ("entries", SdkValue::Int(0))]),
        ),
        ("pendingMerge", SdkValue::Bool(false)),
        ("revision", SdkValue::Int(7)),
    ])
}

/// The name Workspace `n`'s record gives it: every second one has one.
fn name_of(n: i64) -> Option<String> {
    (n % 2 == 0).then(|| format!("w{n}"))
}

/// The keys of a Workspace that [`shown`] compares; `mounted_at` (the
/// record's own time) is left out.
const COMPARED: [&str; 12] = [
    "workspace",
    "branch",
    "running",
    "state",
    "path",
    "commit",
    "base_layer",
    "branch_moved",
    "pending_merge",
    "commands",
    "id",
    "op",
];

/// What `sandbox.get --detail` shows of the daemon's `items`: each by its
/// handle (`s1:<name>`, or `s1:<path>` when its record gives it no name),
/// its Branch, ready, with no command in it, and what its daemon said of
/// it under the rows' names.
fn shown(items: &[SdkValue]) -> Vec<BTreeMap<String, SdkValue>> {
    items
        .iter()
        .map(|item| {
            let path = item.get_text("directory").unwrap().to_owned();
            let name = name_of(item.get_int("namespace").unwrap());
            let ws = format!("s1:{}", name.as_deref().unwrap_or(&path));
            let field = |name: &str| item.get(name).cloned().unwrap();
            BTreeMap::from([
                ("workspace".to_owned(), t(&ws)),
                ("branch".to_owned(), field("branch")),
                ("running".to_owned(), SdkValue::List(Vec::new())),
                ("state".to_owned(), t("ready")),
                ("path".to_owned(), t(&path)),
                ("commit".to_owned(), field("base")),
                ("base_layer".to_owned(), field("baseLayer")),
                ("branch_moved".to_owned(), field("headMovedSinceMount")),
                ("pending_merge".to_owned(), field("pendingMerge")),
                ("commands".to_owned(), SdkValue::List(Vec::new())),
                ("id".to_owned(), field("workspace")),
                ("op".to_owned(), SdkValue::Null),
            ])
        })
        .collect()
}

/// The `workspaces` of answer `got`, each as a name-keyed map of the keys
/// [`shown`] compares.
fn workspaces(got: &SdkValue) -> Vec<BTreeMap<String, SdkValue>> {
    let Some(SdkValue::List(items)) = got.get("workspaces") else {
        panic!("no workspaces in {got:?}")
    };
    items
        .iter()
        .map(|item| match item {
            SdkValue::Map(fields) => fields
                .iter()
                .filter(|&(name, _)| COMPARED.contains(&name.as_str()))
                .cloned()
                .collect(),
            other => panic!("{other:?}"),
        })
        .collect()
}

/// The `stats` section of answer `got`.
fn stats(got: &SdkValue) -> &SdkValue {
    got.get("stats")
        .unwrap_or_else(|| panic!("no stats in {got:?}"))
}

/// Field `name` of each Workspace in `got`'s `stats`, in order.
fn each_stat(got: &SdkValue, name: &str) -> Vec<SdkValue> {
    let Some(SdkValue::List(items)) = stats(got).get("workspaces") else {
        panic!("no stats.workspaces in {got:?}")
    };
    (items.iter())
        .map(|item| {
            item.get(name)
                .cloned()
                .unwrap_or_else(|| panic!("no {name}"))
        })
        .collect()
}

/// What a stand-in daemon saw.
#[derive(Default)]
struct Seen {
    connections: AtomicUsize,
    /// The arguments of each `sandbox.list_workspaces` it answered.
    lists: Mutex<Vec<SdkValue>>,
}

/// A stand-in daemon at its own loopback port that lists `items`. A
/// daemon from before the Workspaces-only option (`old`) answers the whole
/// read model, history included, whatever it is asked.
fn daemon(items: Vec<SdkValue>, old: bool) -> (SocketAddr, Arc<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    let seen = Arc::new(Seen::default());
    let counted = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            counted.connections.fetch_add(1, Ordering::SeqCst);
            let (seen, items) = (counted.clone(), items.clone());
            std::thread::spawn(move || serve(stream, &items, old, &seen));
        }
    });
    (endpoint, seen)
}

/// One stand-in connection: its Hello, then each call's answer until the
/// caller closes it. A Workspace status is answered `Missing`, which a
/// reopen reads as a record whose owner removes it next; the list names
/// each Workspace from its record all the same.
fn serve(stream: std::net::TcpStream, items: &[SdkValue], old: bool, seen: &Seen) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let Ok(mut channel) = duplex::accept(
        stream,
        &DAEMON_PRIVATE,
        duplex::public_key(&CLIENT_PRIVATE).unwrap(),
    ) else {
        return;
    };
    while let Ok(bytes) = channel.receive.receive() {
        let Ok(call) = Call::decode(bytes) else { break };
        let id = call.id;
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
            Request::EndSession => Reply::SessionEnded,
            Request::Status(_) => Reply::Refused(ControlRefusal {
                code: ControlCode::Missing,
                phase: "status".into(),
                moved: None,
                published: None,
                detail: "the stand-in holds no such Workspace".into(),
            }),
            Request::Sdk(sdk) if sdk.method == "sandbox.list_workspaces" => {
                seen.lists.lock().unwrap().push(sdk.args.clone());
                let mut fields = vec![("kind", t("ok")), ("version", t("00000000000000aa"))];
                if old {
                    fields.extend([
                        ("store", map(&[("stats", SdkValue::Null)])),
                        ("project", t("api")),
                        (
                            "branches",
                            SdkValue::List(vec![map(&[("name", t("main"))])]),
                        ),
                        ("moreBranches", SdkValue::Bool(false)),
                        ("commits", SdkValue::List(vec![map(&[("id", t("c1"))])])),
                        ("more", map(&[])),
                        ("layers", SdkValue::List(vec![map(&[("id", t("l1"))])])),
                        ("moreLayers", SdkValue::Bool(false)),
                    ]);
                }
                fields.push(("workspaces", SdkValue::List(items.to_vec())));
                Reply::Sdk(map(&fields))
            }
            Request::Sdk(sdk) if sdk.method == OPERATION => Reply::Sdk(
                CapacityModel {
                    admission: AdmissionModel {
                        pool_vacant: 7,
                        pool_running: 1,
                        reserved_vacant: 1,
                        reserved_running: 0,
                    },
                    retained: RetainedModel::default(),
                }
                .to_sdk(),
            ),
            _ => continue,
        };
        if channel
            .send
            .send(&Answer { id, reply }.encode().unwrap())
            .is_err()
        {
            break;
        }
    }
}

/// The home's records: machine `machine` on `platform` (its daemon an
/// existing file, so nothing looks for a bundle), recorded `running` with
/// its `worker` record when it runs, sqlite Store `shop` on it and project
/// `api`.
fn home_records(home: &Path, machine: &str, platform: &str, worker: Option<(SocketAddr, &str)>) {
    // the host daemon is the test's stand-in (`crate::stand_in_daemon`)
    let mut fields = vec![("name", t(machine)), ("platform", t(platform))];
    // every 2.0 create records its provider name; `native` has none
    let vm_name = format!("layerfs-test-{machine}");
    if platform != "host" {
        fields.push(("vm_name", t(&vm_name)));
    }
    if worker.is_some() {
        fields.push(("state", t("running")));
    }
    write_record(&paths::machine_record(home, machine), &map(&fields)).unwrap();
    if let Some((address, secret)) = worker {
        write_record(
            &paths::worker_record(home, machine),
            &map(&[("address", t(&address.to_string())), ("secret", t(secret))]),
        )
        .unwrap();
    }
    write_record(
        &paths::store_record(home, "shop"),
        &map(&[
            ("name", t("shop")),
            ("kind", t("sqlite")),
            ("binding", SdkValue::Bytes(vec![7; 16])),
            ("cursor", SdkValue::Bytes(vec![8; 32])),
            ("profile", t("normal")),
            ("machine", t(machine)),
        ]),
    )
    .unwrap();
    write_record(
        &paths::project_record(home, "shop", "api"),
        &map(&[("name", t("api")), ("created", SdkValue::Int(5))]),
    )
    .unwrap();
}

/// The daemon keys of the stand-in at `endpoint`.
fn keys(endpoint: SocketAddr) -> SdkValue {
    map(&[
        ("endpoint", t(&endpoint.to_string())),
        ("secret", SdkValue::Bytes(CLIENT_PRIVATE.to_vec())),
        (
            "peer",
            SdkValue::Bytes(duplex::public_key(&DAEMON_PRIVATE).unwrap().to_vec()),
        ),
        ("instance", SdkValue::Bytes(DAEMON_INSTANCE.to_vec())),
    ])
}

/// Sandbox `s1` in `root` (the home, or a worker's root) as the side that
/// runs it records it: a native daemon process (this test's own, so it is
/// found alive) listening at `endpoint`, under the name the home with id
/// `home_id` gives it (`layerfs-<id8>-s1`), with one Workspace record per
/// listed `items`.
fn local_sandbox(root: &Path, home_id: &str, endpoint: SocketAddr, items: &[SdkValue]) {
    let name = format!("layerfs-{}-s1", &home_id[..8]);
    sandbox_named(root, &name, endpoint, items);
}

/// [`local_sandbox`], under the run-folder name `name` (records layout 4):
/// its environment (folders only: its run folder is made) and, in it, the daemon
/// of Store `shop` that the stand-in at `endpoint` plays, with its records
/// and keys in the Sandbox folder's `daemon/shop/`.
fn sandbox_named(root: &Path, name: &str, endpoint: SocketAddr, items: &[SdkValue]) {
    let name = name.to_owned();
    let me = layerfs_os::process::LocalProcess::observe(std::process::id()).unwrap();
    let env = paths::run_root(root).join(&name);
    std::fs::create_dir_all(&env).unwrap();
    let local = |directory: &Path, process: Option<(u32, u64, String)>| {
        DaemonRecord::local(Local {
            platform: "macos".to_owned(),
            name: name.clone(),
            container: "ab".repeat(32),
            runtime: "process",
            uid: home::flock::euid(),
            gid: home::flock::egid(),
            directory: directory.display().to_string(),
            port: process.as_ref().map(|_| endpoint.port()),
            process,
            image: "local".to_owned(),
            labels: Vec::new(),
            network: None,
        })
    };
    let daemon = local(
        &env.join("daemon").join("shop"),
        Some((me.pid, me.start, format!("{:032x}", me.boot.unwrap()))),
    )
    .of_store("shop", 16);
    write_record(
        &paths::sandbox_record(root, "s1"),
        &map(&[
            ("name", t("s1")),
            ("layout", SdkValue::Int(4)),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("id", t("s1")),
            ("runtime", t("process")),
            ("environment", local(&env, None).to_record()),
            (
                "daemons",
                SdkValue::List(vec![map(&[
                    ("store", t("shop")),
                    ("workspaces", SdkValue::Int(16)),
                    ("state", t("started")),
                ])]),
            ),
        ]),
    )
    .unwrap();
    let folder = paths::sandbox_dir(root, "s1").join("daemon").join("shop");
    home::private_dir(folder.parent().unwrap()).unwrap();
    home::private_dir(&folder).unwrap();
    write_record(&folder.join("record.json"), &daemon.to_record()).unwrap();
    layerfs_home::secret::keys::save_daemon_keys(&folder, &keys(endpoint)).unwrap();
    for item in items {
        let id = item.get_text("workspace").unwrap();
        let n = item.get_int("namespace").unwrap();
        let record = WorkspaceRecord::mounted(
            id.to_owned(),
            name_of(n).as_deref(),
            ("api", "shop"),
            (
                item.get_text("branch").unwrap(),
                item.get_text("directory").unwrap(),
            ),
            n,
        );
        let file = paths::sandbox_dir(root, "s1")
            .join("workspace")
            .join(format!("{id}.json"));
        record.write(&file).unwrap();
    }
}

/// Every file under `root` with its inode, modification time and size:
/// each record, key file, lock and lease. The call log (`trace/`) is left
/// out: the call surface appends one line to it for every public call
/// (#659), a get included, and that is not this change's. So is each
/// `observed.json`: a get that reached the daemon notes when there.
fn files(root: &Path) -> BTreeMap<PathBuf, (u64, i64, i64, u64)> {
    let mut found = BTreeMap::new();
    let mut folders = vec![root.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).unwrap() {
            let path = entry.unwrap().path();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            if path == root.join("trace") || path.file_name() == Some("observed.json".as_ref()) {
                continue;
            }
            if meta.is_dir() {
                folders.push(path);
            } else {
                found.insert(
                    path,
                    (meta.ino(), meta.mtime(), meta.mtime_nsec(), meta.len()),
                );
            }
        }
    }
    found
}

/// One public call on `home` before the get under test. The first call a
/// process makes on a home writes the home's built-in machine records
/// (once, #535 R6), whichever call it is, so the get is not that call.
fn settle(home: &Path) {
    layerfs_api::call(
        Some(crate::root::root_of(home)),
        "sandbox.list",
        SdkValue::Null,
        &mut |_| {},
    )
    .unwrap();
}

/// A Store being pushed, as far as another call can see it: its record
/// carries a running `store.move` intent and its lock is held. The lock is
/// released when the answer drops.
fn pushing(home: &Path) -> impl Drop {
    let op =
        layerfs_home::record::intent::Op::begin("store.move", "check", SdkValue::Null).unwrap();
    let record = layerfs_store::admin::record::store::StoreRecord::read(home, "shop")
        .unwrap()
        .unwrap();
    record
        .with(layerfs_home::record::intent::FIELD, op.to_record().clone())
        .write(home)
        .unwrap();
    layerfs_store::admin::record::store::lock(home, "shop").unwrap()
}

/// `root` (a home or a worker's root) holds no trace of a lease or an open
/// Store of `shop`, and no run root was made in it.
fn untouched(root: &Path) {
    assert!(
        !paths::lease_dir(root, "shop").exists(),
        "a lease folder was made in {}",
        root.display()
    );
    assert!(!lease::held_here(root, "shop"));
    let file = paths::store_file(root, "shop");
    assert!(!file.exists(), "a Store file was made");
    assert!(
        !layerfs_store::admin::open::close::close(&file).unwrap(),
        "the Store was open in this process"
    );
    // a run root holds no more than the environment folder a fixture made
    let made: Vec<_> = std::fs::read_dir(paths::run_root(root))
        .map(|entries| entries.flatten().map(|e| e.file_name()).collect())
        .unwrap_or_default();
    assert!(
        made.len() <= 1 && made.iter().all(|n| n.to_string_lossy().ends_with("-s1")),
        "a run root was made in {}: {made:?}",
        root.display()
    );
}

/// The answer's fields a client reads for a running Sandbox that answered.
fn running(got: &SdkValue, items: &[SdkValue]) {
    assert_eq!(got.get_text("sandbox"), Some("s1"), "{got:?}");
    assert_eq!(
        got.get("stores"),
        Some(&SdkValue::List(vec![t("shop")])),
        "{got:?}"
    );
    assert_eq!(got.get_text("state"), Some("ready"), "{got:?}");
    assert_eq!(workspaces(got), shown(items), "{got:?}");
    for gone in ["name", "next_page_pos", "down_reason", "down", "daemon"] {
        assert!(got.get(gone).is_none(), "{gone}: {got:?}");
    }
    let stats = stats(got);
    let capacity = stats
        .get("daemon_capacity")
        .unwrap_or_else(|| panic!("{got:?}"));
    let admission = capacity.get("admission").unwrap();
    assert_eq!(admission.get_int("pool_vacant"), Some(7), "{capacity:?}");
    assert_eq!(got.get_int("workspace_capacity"), Some(16), "{got:?}");
    // each Workspace's stats, by handle, in the list's order: no overlay
    // file (these fixtures have no run folder) and no cgroup of its own,
    // for the Sandbox's own `usage_reason` (`host_process` for these
    // host-process Sandboxes, `not_observed` when the side that runs one
    // did not answer)
    let handles: Vec<SdkValue> = (shown(items).into_iter())
        .map(|workspace| workspace["workspace"].clone())
        .collect();
    assert_eq!(each_stat(got, "workspace"), handles, "{got:?}");
    let reason = stats.get("usage_reason").cloned().unwrap_or_default();
    assert_eq!(each_stat(got, "usage_reason"), vec![reason; items.len()]);
    assert_eq!(each_stat(got, "usage"), vec![SdkValue::Null; items.len()]);
    // what only reopens the Sandbox is never shown: `daemon` is the process
    // a monitoring read saw (layerfs-project#164), `{ pid, started_at }`,
    // or null when the side that runs it did not say; never the record's
    // directory, port, runtime id or forward
    match stats.get("daemon") {
        Some(SdkValue::Map(fields)) => {
            let names: Vec<&str> = fields.iter().map(|(name, _)| name.as_str()).collect();
            assert_eq!(names, ["pid", "started_at"], "{got:?}");
        }
        Some(SdkValue::Null) => {}
        other => panic!("{other:?} in {got:?}"),
    }
}

/// Every list the stand-in answered asked for the Workspaces alone, named
/// the project and carried no PostgreSQL selection.
fn asked_workspaces_only(seen: &Seen, items: &[SdkValue]) {
    let lists = seen.lists.lock().unwrap();
    // records layout 4: a daemon is asked once per project its Workspace
    // records here name, so one holding none is not asked
    assert_eq!(lists.is_empty(), items.is_empty(), "{lists:?}");
    for args in lists.iter() {
        assert_eq!(
            args.get("history"),
            Some(&SdkValue::Bool(false)),
            "{args:?}"
        );
        assert_eq!(args.get_text("project"), Some("api"), "{args:?}");
        assert!(args.get("postgresql").is_none(), "{args:?}");
    }
}

#[cfg(target_os = "macos")]
#[test]
fn a_native_sandbox_s_get_takes_no_lease_and_writes_nothing() {
    let _daemon = crate::stand_in_daemon();
    for count in [0, 1, 4] {
        let items: Vec<SdkValue> = (1..=count).map(item).collect();
        let (endpoint, seen) = daemon(items.clone(), false);
        let home = tempdir(&format!("native-{count}"));
        let id = home::open(&home).unwrap().id;
        home_records(&home, layerfs_home::names::HOST_MACHINE, "host", None);
        local_sandbox(&home, &id, endpoint, &items);
        settle(&home);
        let _push = pushing(&home);
        let before = files(&home);
        let at = Instant::now();
        let got = get(&home).unwrap();
        // the Store's lock was held throughout: a get that took it would
        // still be waiting, and one that read the intent would be `Busy`
        assert!(at.elapsed() < Duration::from_secs(10), "{:?}", at.elapsed());
        running(&got, &items);
        assert_eq!(files(&home), before, "a get changed a file in the home");
        untouched(&home);
        asked_workspaces_only(&seen, &items);
        // a second get is the same answer, from the connection it kept
        let again = get(&home).unwrap();
        assert_eq!(workspaces(&again), shown(&items));
        assert_eq!(seen.connections.load(Ordering::SeqCst), 1);
        assert_eq!(files(&home), before);
        untouched(&home);
        std::fs::remove_dir_all(home).unwrap();
    }
}

#[cfg(target_os = "macos")]
#[test]
fn the_holder_of_the_store_finds_no_lease_after_a_get() {
    let _daemon = crate::stand_in_daemon();
    let items = vec![item(1)];
    let (endpoint, _seen) = daemon(items.clone(), false);
    let home = tempdir("holder");
    let id = home::open(&home).unwrap().id;
    home_records(&home, layerfs_home::names::HOST_MACHINE, "host", None);
    local_sandbox(&home, &id, endpoint, &items);
    settle(&home);
    let push = pushing(&home);
    running(&get(&home).unwrap(), &items);
    // what `store push`, `pull`, `remove` and `disconnect` check under the
    // Store's lock: no process holds the Store. The Sandbox's own record is
    // what still holds it, as it did before any get.
    assert_eq!(
        lease::read_holders(&home, "shop").unwrap(),
        (Vec::new(), Vec::new())
    );
    let refusal = layerfs_sandbox::status::inventory::store_idle(&home, "shop").unwrap_err();
    assert_eq!(refusal.code, "InUse", "{refusal:?}");
    let Some(SdkValue::List(related)) = refusal.detail.get("related") else {
        panic!("{refusal:?}")
    };
    let related: Vec<_> = related
        .iter()
        .map(|entry| (entry.get_text("kind"), entry.get_text("name")))
        .collect();
    assert_eq!(related, [(Some("sandbox"), Some("s1"))], "{refusal:?}");
    drop(push);
    std::fs::remove_dir_all(home).unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn a_daemon_from_before_the_option_gives_the_same_answer() {
    let _daemon = crate::stand_in_daemon();
    let items: Vec<SdkValue> = (1..=4).map(item).collect();
    let mut answers = Vec::new();
    for old in [false, true] {
        let (endpoint, seen) = daemon(items.clone(), old);
        let home = tempdir(&format!("old-{old}"));
        let id = home::open(&home).unwrap().id;
        home_records(&home, layerfs_home::names::HOST_MACHINE, "host", None);
        local_sandbox(&home, &id, endpoint, &items);
        settle(&home);
        let got = get(&home).unwrap();
        running(&got, &items);
        asked_workspaces_only(&seen, &items);
        // the answer's own field names, the Workspaces' included
        let SdkValue::Map(fields) = &got else {
            panic!("{got:?}")
        };
        let names: Vec<String> = fields.iter().map(|(name, _)| name.clone()).collect();
        answers.push((names, workspaces(&got)));
        untouched(&home);
        std::fs::remove_dir_all(home).unwrap();
    }
    assert_eq!(answers[0], answers[1]);
    // nothing of the read model's history half reaches the answer
    for field in ["branches", "commits", "layers", "store", "version", "kind"] {
        assert!(!answers[1].0.iter().any(|name| name == field), "{field}");
    }
}

/// A get reopens a Sandbox by the run-folder name its record holds, on
/// this process's side and on a worker's: the name a new Sandbox gets
/// (`layerfs-<id8>-s1`) like the earlier one every other test here records
/// (layerfs-project#180). A record under any other name is refused, with
/// nothing it names used.
#[cfg(target_os = "macos")]
#[test]
fn a_get_reopens_a_sandbox_under_the_name_its_record_holds() {
    let _daemon = crate::stand_in_daemon();
    let items = vec![item(1)];
    // native: this process reopens it
    let (endpoint, seen) = daemon(items.clone(), false);
    let home = tempdir("named-native");
    let id = home::open(&home).unwrap().id;
    home_records(&home, layerfs_home::names::HOST_MACHINE, "host", None);
    sandbox_named(&home, &format!("layerfs-{}-s1", &id[..8]), endpoint, &items);
    running(&get(&home).unwrap(), &items);
    asked_workspaces_only(&seen, &items);
    std::fs::remove_dir_all(home).unwrap();

    // a machine's worker reopens it under its root, with the caller's id
    let (endpoint, seen) = daemon(items.clone(), false);
    let scratch = tempdir("named-worker");
    let (home, root) = (scratch.join("home"), scratch.join("data"));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let id = home::open(&home).unwrap().id;
    home_records(&home, "box", "docker", Some((worker(&root), "k")));
    worker_sandbox(&home);
    sandbox_named(&root, &format!("layerfs-{}-s1", &id[..8]), endpoint, &items);
    running(&get(&home).unwrap(), &items);
    asked_workspaces_only(&seen, &items);
    std::fs::remove_dir_all(scratch).unwrap();

    // neither name: refused before the daemon is asked
    let (endpoint, seen) = daemon(items.clone(), false);
    let home = tempdir("named-other");
    let id = home::open(&home).unwrap().id;
    home_records(&home, layerfs_home::names::HOST_MACHINE, "host", None);
    sandbox_named(&home, &format!("other-{}-s1", &id[..8]), endpoint, &items);
    let (code, message) = get(&home).unwrap_err();
    assert_eq!(code, "InvalidInput", "{message}");
    assert!(message.contains("neither used nor deleted"), "{message}");
    assert_eq!(seen.connections.load(Ordering::SeqCst), 0);
    std::fs::remove_dir_all(home).unwrap();
}

/// A worker serving `root` behind secret `k`, once it answers.
fn worker(root: &Path) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let served = root.to_owned();
    std::thread::spawn(move || layerfs_api::worker::serve(listener, "k".to_owned(), served));
    let endpoint = layerfs_api::worker::Endpoint {
        address,
        secret: "k".to_owned(),
    };
    for _ in 0..200 {
        if layerfs_api::worker::ping(&endpoint).is_ok() {
            return address;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("the worker did not answer within 2 s");
}

/// Sandbox `s1` on machine `box` as the home records it: reached through
/// that machine's worker.
fn worker_sandbox(home: &Path) {
    write_record(
        &paths::sandbox_record(home, "s1"),
        &map(&[
            ("name", t("s1")),
            ("layout", SdkValue::Int(4)),
            ("machine", t("box")),
            ("id", t("s1")),
            (
                "daemons",
                SdkValue::List(vec![map(&[("store", t("shop")), ("state", t("started"))])]),
            ),
        ]),
    )
    .unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn a_worker_runs_a_get_s_reads_without_a_record_or_a_store() {
    let _daemon = crate::stand_in_daemon();
    for count in [0, 1, 4] {
        let items: Vec<SdkValue> = (1..=count).map(item).collect();
        let (endpoint, seen) = daemon(items.clone(), false);
        let scratch = tempdir(&format!("worker-{count}"));
        let (home, root) = (scratch.join("home"), scratch.join("data"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let id = home::open(&home).unwrap().id;
        home_records(&home, "box", "docker", Some((worker(&root), "k")));
        worker_sandbox(&home);
        local_sandbox(&root, &id, endpoint, &items);
        settle(&home);
        let _push = pushing(&home);
        let (before, guest) = (files(&home), files(&root));
        let got = get(&home).unwrap();
        running(&got, &items);
        asked_workspaces_only(&seen, &items);
        // the caller's side: no lease, no Store, no record changed
        assert_eq!(files(&home), before, "a get changed a file in the home");
        untouched(&home);
        // the worker's side: it kept neither record the caller sent and
        // opened no Store under its root
        assert_eq!(files(&root), guest, "a get changed a file under the root");
        assert!(!paths::store_record(&root, "shop").exists());
        assert!(!paths::project_record(&root, "shop", "api").exists());
        untouched(&root);
        std::fs::remove_dir_all(scratch).unwrap();
    }
}

#[cfg(target_os = "macos")]
#[test]
fn a_worker_leaves_the_records_it_holds_as_they_are() {
    let _daemon = crate::stand_in_daemon();
    let items = vec![item(1), item(2)];
    let (endpoint, _seen) = daemon(items.clone(), false);
    let scratch = tempdir("worker-kept");
    let (home, root) = (scratch.join("home"), scratch.join("data"));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let id = home::open(&home).unwrap().id;
    home_records(&home, "box", "docker", Some((worker(&root), "k")));
    worker_sandbox(&home);
    local_sandbox(&root, &id, endpoint, &items);
    // records another call would rewrite: a Store record that is not the
    // thin one, and a project record of another `created` than the caller's
    let store = map(&[("name", t("shop")), ("kind", t("sqlite")), ("old", t("x"))]);
    write_record(&paths::store_record(&root, "shop"), &store).unwrap();
    let project = map(&[("name", t("api")), ("created", SdkValue::Int(1))]);
    write_record(&paths::project_record(&root, "shop", "api"), &project).unwrap();
    settle(&home);
    let guest = files(&root);
    running(&get(&home).unwrap(), &items);
    assert_eq!(files(&root), guest, "a get changed a file under the root");
    let kept = |path: &Path| read_record(path).unwrap();
    assert_eq!(kept(&paths::store_record(&root, "shop")), Some(store));
    assert_eq!(
        kept(&paths::project_record(&root, "shop", "api")),
        Some(project)
    );
    assert!(!paths::lease_dir(&root, "shop").exists());
    untouched(&root);
    std::fs::remove_dir_all(scratch).unwrap();
}

#[test]
fn a_stopped_machine_s_get_is_its_record_and_touches_nothing() {
    let _daemon = crate::stand_in_daemon();
    // a machine that records no worker: nothing starts it (#535 D11)
    let home = tempdir("stopped");
    home::open(&home).unwrap();
    home_records(&home, "box", "docker", None);
    worker_sandbox(&home);
    settle(&home);
    let _push = pushing(&home);
    let before = files(&home);
    let got = get(&home).unwrap();
    // blocked by its stopped machine, and not asked: no Workspaces, no stats
    assert_eq!(got.get_text("state"), Some("blocked"), "{got:?}");
    let by = got.get("blocked_by").unwrap_or_else(|| panic!("{got:?}"));
    assert_eq!(
        (by.get_text("machine"), by.get_text("reason")),
        (Some("box"), Some("stopped")),
        "{got:?}"
    );
    let why = got.get_text("message").unwrap_or_else(|| panic!("{got:?}"));
    assert!(why.contains("machine box is stopped"), "{why}");
    unasked(&got);
    assert_eq!(files(&home), before, "a get changed a file in the home");
    untouched(&home);
    std::fs::remove_dir_all(home).unwrap();
}

/// A get whose daemon was not asked: no Workspaces and no stats, and
/// control's own constant `workspace_capacity` there all the same.
fn unasked(got: &SdkValue) {
    for field in ["workspaces", "stats"] {
        let value = got.get(field).unwrap_or(&SdkValue::Null);
        assert_eq!(value, &SdkValue::Null, "{field}: {got:?}");
    }
    assert_eq!(got.get_int("workspace_capacity"), Some(16), "{got:?}");
}

/// The sides a get's Workspace list is built on (records layout 4: no
/// call of this build forwards a daemon's port, so none is forwarded).
const SIDES: [&str; 2] = [layerfs_home::names::HOST_MACHINE, "worker"];

/// Sandbox `s1` with Workspaces `items` on `side`: the scratch folder to
/// remove, the home, and the root that keeps the Sandbox's Workspace and
/// exec records (the home itself, but a worker's root on `worker`).
fn on_side(side: &str, tag: &str, items: &[SdkValue]) -> (PathBuf, PathBuf, PathBuf) {
    let (endpoint, _seen) = daemon(items.to_vec(), false);
    let scratch = tempdir(&format!("{tag}-{side}"));
    let (home, root) = (scratch.join("home"), scratch.join("data"));
    let id = home::open(&home).unwrap().id;
    match side {
        layerfs_home::names::HOST_MACHINE => {
            home_records(&home, layerfs_home::names::HOST_MACHINE, "host", None);
            local_sandbox(&home, &id, endpoint, items);
            (scratch, home.clone(), home)
        }
        "worker" => {
            std::fs::create_dir_all(&root).unwrap();
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
            home_records(&home, "box", "docker", Some((worker(&root), "k")));
            worker_sandbox(&home);
            local_sandbox(&root, &id, endpoint, items);
            (scratch, home, root)
        }
        _ => unreachable!("{side}"),
    }
}

/// Field `name` of each Workspace `got` lists, in order.
fn each(got: &SdkValue, name: &str) -> Vec<SdkValue> {
    (workspaces(got).iter())
        .map(|workspace| {
            workspace
                .get(name)
                .cloned()
                .unwrap_or_else(|| panic!("no {name}"))
        })
        .collect()
}

/// Another client: a process that is not this one, which owns a command's
/// record as the client that started the command does while it runs.
struct Client(std::process::Child);

impl Client {
    fn start() -> Self {
        let sleep = std::process::Command::new("/bin/sleep").arg("60").spawn();
        Client(sleep.expect("/bin/sleep starts"))
    }

    /// How a record names it its owner: its id, start time and boot.
    fn owner(&self) -> SdkValue {
        let me = layerfs_os::process::LocalProcess::observe(self.0.id()).unwrap();
        map(&[
            ("pid", SdkValue::Int(i64::from(me.pid))),
            ("pid_start", t(&me.start.to_string())),
            ("pid_boot", t(&format!("{:032x}", me.boot.unwrap()))),
        ])
    }

    /// Ends it, as a client that crashed: its records stay.
    fn end(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.end();
    }
}

/// One command `sandbox.get` lists under `commands`.
fn command(
    exec_id: &str,
    started: i64,
    tag: Option<&str>,
    program: Option<&str>,
    caller: Option<&str>,
) -> SdkValue {
    map(&[
        ("exec", t(exec_id)),
        ("started_at", t(&layerfs_home::reply::time::iso(started))),
        ("program", SdkValue::opt_text(program.map(str::to_owned))),
        ("tag", SdkValue::opt_text(tag.map(str::to_owned))),
        ("caller", SdkValue::opt_text(caller.map(str::to_owned))),
    ])
}

/// The exec ids `ids` as a Workspace's `running` lists them.
fn execs(ids: &[&str]) -> SdkValue {
    SdkValue::List(ids.iter().map(|id| t(id)).collect())
}

#[cfg(target_os = "macos")]
#[test]
fn a_get_lists_the_commands_another_client_runs_in_each_workspace() {
    let _daemon = crate::stand_in_daemon();
    let _turn = inspect_turn();
    use layerfs_sandbox::exec::id::ExecId;
    use layerfs_sandbox::record::exec::{file, ExecRecord};
    for side in SIDES {
        let items: Vec<SdkValue> = (1..=4).map(item).collect();
        let (scratch, home, root) = on_side(side, "running", &items);
        let folder = paths::sandbox_dir(&root, "s1");
        let mut other = Client::start();
        // the record `workspace.exec` keeps while its command runs, in the
        // Workspace `n`, owned by `owner`; `old` leaves out the fields a
        // record had none of before layerfs-project#178
        let record = |n: i64, id: &str, started: i64, owner: SdkValue, old: bool| {
            let workspace = format!("{n:064x}");
            let exec = ExecId::parse(id).unwrap();
            let (tag, line) = match id {
                "e-tagged" => (Some("dsh:s9:t1"), "CI=1 npm test -- --token=zq9"),
                _ => (None, "sleep 60"),
            };
            let caller = match id {
                "e-tagged" => Some("dsh_0123456789abcdef0123456789abcdef"),
                _ => None,
            };
            let mut made = ExecRecord::new(&exec, &workspace, ("/workspaces", None))
                .started_by(tag, caller, line);
            made.started = started;
            made.owner = owner;
            let SdkValue::Map(fields) = made.encode() else {
                panic!()
            };
            let fields = (fields.into_iter()).filter(|(name, _)| {
                !(old && matches!(name.as_str(), "tag" | "program" | "caller"))
            });
            let path = file(&folder, &workspace, id);
            layerfs_home::disk::write_entity(&path, &SdkValue::Map(fields.collect())).unwrap();
            path
        };
        let tagged = record(2, "e-tagged", 2_000, other.owner(), false);
        record(2, "e-plain", 1_000, other.owner(), false);
        record(3, "e-before", 3_000, other.owner(), true);
        // a command whose owner is gone: its record is stale
        let stale = record(1, "e-stale", 500, map(&[("pid", SdkValue::Int(0))]), false);
        settle(&home);
        let _push = pushing(&home);
        let before = (files(&home), files(&root));

        let got = get(&home).unwrap();
        assert_eq!(got.get_text("state"), Some("ready"), "{side}: {got:?}");
        assert_eq!(got.get_int("workspace_capacity"), Some(16), "{side}");
        let none = SdkValue::List(Vec::new());
        assert_eq!(
            each(&got, "commands"),
            [
                none.clone(),
                SdkValue::List(vec![
                    command("e-plain", 1_000, None, Some("sleep"), None),
                    command(
                        "e-tagged",
                        2_000,
                        Some("dsh:s9:t1"),
                        Some("npm"),
                        Some("dsh_0123456789abcdef0123456789abcdef"),
                    ),
                ]),
                SdkValue::List(vec![command("e-before", 3_000, None, None, None)]),
                none.clone(),
            ],
            "{side}: {got:?}"
        );
        assert_eq!(
            each(&got, "running"),
            [
                none.clone(),
                execs(&["e-plain", "e-tagged"]),
                execs(&["e-before"]),
                none.clone(),
            ],
            "{side}: {got:?}"
        );
        // nothing of a command but its program is shown
        let text = format!("{got:?}");
        for kept_out in ["zq9", "token", "CI=1"] {
            assert!(!text.contains(kept_out), "{side}: {kept_out}");
        }
        // a read: every record is as it was, the stale one included
        assert_eq!((files(&home), files(&root)), before, "{side}");
        untouched(&home);

        // a command that ended: its owner removed its record
        std::fs::remove_file(&tagged).unwrap();
        let got = get(&home).unwrap();
        assert_eq!(
            each(&got, "commands")[1],
            SdkValue::List(vec![command("e-plain", 1_000, None, Some("sleep"), None)]),
            "{side}: {got:?}"
        );
        assert_eq!(each(&got, "running")[1], execs(&["e-plain"]), "{side}");

        // the other client is gone: what it left is stale, listed no more
        // and still there for the cancel, unmount or close that ends it
        other.end();
        let got = get(&home).unwrap();
        assert_eq!(each(&got, "running"), vec![none.clone(); 4], "{side}");
        assert_eq!(each(&got, "commands"), vec![none; 4], "{side}: {got:?}");
        assert!(stale.exists() && file(&folder, &format!("{:064x}", 3), "e-before").exists());
        std::fs::remove_dir_all(scratch).unwrap();
    }
}

#[test]
fn mount_exec_commit_and_unmount_do_not_open_sqlite_store_file() {
    use layerfs_content::ObjectId;
    use layerfs_history::{
        BranchId, BranchRecord, BranchSnapshot, CommitId, HistoryName, LayerId, LayerStackId,
    };
    use layerfs_protocol::daemon::{MountReceipt, ReadyMount, WorkspaceToken};

    const EMPTY_SHA256: [u8; 32] = [
        0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f, 0xb9,
        0x24, 0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95, 0x99, 0x1b, 0x78, 0x52,
        0xb8, 0x55,
    ];

    let _env_turn = crate::stand_in_daemon();
    let home = tempdir("no-store-open");
    home::open(&home).unwrap();
    home_records(&home, layerfs_home::names::HOST_MACHINE, "host", None);

    let ws_target = home.join("ws-target");
    home::private_dir(&ws_target).unwrap();
    let ws_target_str = ws_target.canonicalize().unwrap().display().to_string();

    let trace_file = home.join("trace.jsonl");
    struct TraceEnv {
        prev_trace: Option<std::ffi::OsString>,
        prev_step: Option<std::ffi::OsString>,
    }
    impl Drop for TraceEnv {
        fn drop(&mut self) {
            match &self.prev_trace {
                Some(v) => std::env::set_var("LAYERFS_TRACE", v),
                None => std::env::remove_var("LAYERFS_TRACE"),
            }
            match &self.prev_step {
                Some(v) => std::env::set_var("LAYERFS_TRACE_STEP", v),
                None => std::env::remove_var("LAYERFS_TRACE_STEP"),
            }
        }
    }
    let _trace_guard = TraceEnv {
        prev_trace: std::env::var_os("LAYERFS_TRACE"),
        prev_step: std::env::var_os("LAYERFS_TRACE_STEP"),
    };
    std::env::set_var("LAYERFS_TRACE", &trace_file);
    std::env::set_var("LAYERFS_TRACE_STEP", "1");

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    let target_clone = ws_target_str.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let target_dir = target_clone.clone();
            std::thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
                let Ok(mut channel) = duplex::accept(
                    stream,
                    &DAEMON_PRIVATE,
                    duplex::public_key(&CLIENT_PRIVATE).unwrap(),
                ) else {
                    return;
                };
                let root = ObjectId::for_bytes(b"no-store-open-root");
                let mut bound_token = None;
                while let Ok(bytes) = channel.receive.receive() {
                    let Ok(call) = Call::decode(bytes) else { break };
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
                        Request::MountNamed {
                            workspace, branch, ..
                        }
                        | Request::MountNamedPlaced {
                            workspace, branch, ..
                        } => {
                            let tok = WorkspaceToken {
                                workspace,
                                namespace: 11,
                            };
                            bound_token = Some(tok);
                            let binding = BranchSnapshot {
                                branch: BranchRecord {
                                    forked_from: None,
                                    id: BranchId::from_authority([1; 16]),
                                    stack: LayerStackId::from_authority([2; 16]),
                                    name: HistoryName::new(&branch).unwrap(),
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
                        Request::AttachWith { token, .. }
                        | Request::AttachNamed { token, .. }
                        | Request::Attach(token) => Reply::Ready(Box::new(ReadyMount {
                            token,
                            directory: target_dir.clone(),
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
                                max_write: 1 << 17,
                                max_readahead: 1 << 17,
                                max_background: 1,
                                congestion_threshold: 1,
                                page_size: 4096,
                                loops: 1,
                                abort_bound: true,
                            },
                        })),
                        Request::Commit(_) => {
                            Reply::Committed(layerfs_history::CommitOutcome::UpToDate {
                                head: Some(CommitId::from_bytes([0x12; 33]).unwrap()),
                                root,
                            })
                        }
                        Request::Status(token) => {
                            Reply::Status(Box::new(layerfs_protocol::daemon::WorkspaceStatus {
                                token,
                                binding: BranchSnapshot {
                                    branch: BranchRecord {
                                        forked_from: None,
                                        id: BranchId::from_authority([1; 16]),
                                        stack: LayerStackId::from_authority([2; 16]),
                                        name: HistoryName::new("main").unwrap(),
                                        base_layer: LayerId::from_bytes([0x32; 33]).unwrap(),
                                        head_commit: Some(
                                            CommitId::from_bytes([0x12; 33]).unwrap(),
                                        ),
                                    },
                                    head_root: Some(root),
                                    base_root: root,
                                    effective_root: root,
                                    scope: ObjectId::for_bytes(b"scope"),
                                    profile: layerfs_content::filesystem::profile_id(),
                                },
                                activity: layerfs_protocol::daemon::Activity::Idle,
                                epoch: 1,
                                epoch_saturated: false,
                                published: None,
                                local: None,
                                local_failure: Some(ControlRefusal {
                                    code: ControlCode::Failed,
                                    phase: "observe".to_owned(),
                                    moved: None,
                                    published: None,
                                    detail: "stand-in".to_owned(),
                                }),
                                kernel: None,
                            }))
                        }
                        Request::Unmount(control) => Reply::Unmounted(control.token),
                        Request::EndSession => Reply::SessionEnded,
                        _ => break,
                    };
                    let _ = bound_token;
                    if channel
                        .send
                        .send(&Answer { id: call.id, reply }.encode().unwrap())
                        .is_err()
                    {
                        break;
                    }
                }
            });
        }
    });

    // Write host sandbox + recorded daemon pointing to stand-in, with NO SQLite Store file!
    let me = layerfs_os::process::LocalProcess::observe(std::process::id()).unwrap();
    let home_id = layerfs_home::disk::opened(&home).unwrap().id;
    let deploy = layerfs_sandbox::route::machine::Deploy {
        container_prefix: Some(layerfs_home::names::provider_prefix(&home_id)),
        ..Default::default()
    };
    let env_name = layerfs_sandbox::lifecycle::serve::sandbox_name(
        Some(&deploy),
        layerfs_home::names::HOST_ENVIRONMENT,
    )
    .unwrap();
    let host_env_dir = paths::run_root(&home).join(&env_name);
    home::private_dir(&host_env_dir).unwrap();
    let platform = if cfg!(target_os = "macos") {
        "macos".to_owned()
    } else {
        "linux".to_owned()
    };
    let local_rec = |dir: &Path, process: Option<(u32, u64, String)>| {
        DaemonRecord::local(Local {
            platform: platform.clone(),
            name: env_name.clone(),
            container: "ab".repeat(32),
            runtime: "process",
            uid: home::flock::euid(),
            gid: home::flock::egid(),
            directory: dir.display().to_string(),
            port: process.as_ref().map(|_| endpoint.port()),
            process,
            image: "local".to_owned(),
            labels: Vec::new(),
            network: None,
        })
    };
    let daemon_run = host_env_dir.join("daemon").join("shop");
    home::private_dir(daemon_run.parent().unwrap()).unwrap();
    home::private_dir(&daemon_run).unwrap();
    let daemon_rec = local_rec(
        &daemon_run,
        Some((me.pid, me.start, format!("{:032x}", me.boot.unwrap()))),
    )
    .of_store("shop", 16);
    let sb_dir = paths::sandbox_dir(&home, layerfs_home::names::HOST_ENVIRONMENT);
    home::private_dir(&sb_dir).unwrap();
    home::private_dir(&sb_dir.join("workspace")).unwrap();
    let daemon_dir = sb_dir.join("daemon").join("shop");
    home::private_dir(daemon_dir.parent().unwrap()).unwrap();
    home::private_dir(&daemon_dir).unwrap();
    write_record(&daemon_dir.join("record.json"), &daemon_rec.to_record()).unwrap();
    layerfs_home::secret::keys::save_daemon_keys(&daemon_dir, &keys(endpoint)).unwrap();
    write_record(
        &paths::sandbox_record(&home, layerfs_home::names::HOST_ENVIRONMENT),
        &map(&[
            ("name", t(layerfs_home::names::HOST_ENVIRONMENT)),
            ("layout", SdkValue::Int(4)),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("id", t("s-host")),
            ("runtime", t("process")),
            ("environment", local_rec(&host_env_dir, None).to_record()),
            (
                "daemons",
                SdkValue::List(vec![map(&[
                    ("store", t("shop")),
                    ("workspaces", SdkValue::Int(16)),
                    ("state", t("started")),
                ])]),
            ),
        ]),
    )
    .unwrap();

    // Confirm no SQLite Store file exists at all.
    assert!(!paths::store_file(&home, "shop").exists());

    let api_ok = |op_name: &str, args: &[(&str, SdkValue)]| {
        let fields: Vec<(String, SdkValue)> = args
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect();
        layerfs_api::call(
            Some(crate::root::root_of(&home)),
            op_name,
            SdkValue::Map(fields),
            &mut |_| {},
        )
    };

    // Note: pass branch != "main" or valid branch (workspace.mount allows branch != "main").
    let mounted = api_ok(
        "workspace.mount",
        &[
            ("project", t("shop/api")),
            ("branch", t("agent")),
            ("host", SdkValue::Bool(true)),
            ("path", t(&ws_target_str)),
            ("name", t("m1")),
        ],
    );
    assert!(
        mounted.is_ok(),
        "workspace.mount must not open Store file: {mounted:?}"
    );

    let ran = api_ok(
        "workspace.exec",
        &[("workspace", t("host:m1")), ("command", t("true"))],
    );
    assert!(
        ran.is_ok(),
        "workspace.exec must not open Store file: {ran:?}"
    );

    let committed = api_ok("workspace.commit", &[("workspace", t("host:m1"))]);
    assert!(
        committed.is_ok(),
        "workspace.commit without --expected must not open Store file: {committed:?}"
    );

    // Status and commit --expected DO need to open the SQLite Store and thus refuse because
    // the Store file is absent.
    let status_err = api_ok("workspace.status", &[("workspace", t("host:m1"))])
        .expect_err("workspace.status still requires SQLite Store");
    assert!(!status_err.code.is_empty());

    let expected_err = api_ok(
        "workspace.commit",
        &[
            ("workspace", t("host:m1")),
            ("expected", t(&"12".repeat(33))),
        ],
    );
    assert!(expected_err.is_err(), "commit --expected still opens Store");

    let unmounted = api_ok("workspace.unmount", &[("workspace", t("host:m1"))]);
    assert!(
        unmounted.is_ok(),
        "workspace.unmount must not open Store file: {unmounted:?}"
    );

    let trace_text = std::fs::read_to_string(&trace_file).unwrap_or_default();
    assert!(
        !trace_text.contains("\"store_open\""),
        "Mount/Exec/Commit/Unmount must not emit store_open step: {trace_text}"
    );

    layerfs_sandbox::lifecycle::registry::forget(&sb_dir).unwrap();
    let _ = std::fs::remove_dir_all(home);
}
