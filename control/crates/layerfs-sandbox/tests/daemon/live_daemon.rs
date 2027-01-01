//! A mount uses the running daemon of its Store as it is (owner
//! 2026-12-28, layerfs-project#542): `store connect` changes a PostgreSQL
//! Store's address or login only while nothing uses the Store, so placement
//! compares no login, replaces no daemon for one and asks no server. A
//! process that reached an earlier daemon of the Store takes the one another
//! process started since for what it is.
//!
//! No server and no daemon runs: a stand-in on a loopback port answers what
//! it holds, and a `sleep` stands for its process.
use layerfs_home::disk::{private_dir, write_record};
use layerfs_protocol::daemon::{Answer, Call, DaemonBuild, DaemonPhase, DaemonStatus};
use layerfs_protocol::daemon::{Reply, Request, StoreSession};
use layerfs_protocol::duplex;
use layerfs_protocol::provision::daemon_setup::{DaemonLimits, DaemonSetup, KernelRoute};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_protocol::{DaemonStore, StoreAuthority};
use layerfs_sandbox::record::{discovery, DaemonRecord, Local, WorkspaceRecord};
use layerfs_sandbox::route::machine::{Deploy, Host, Message};
use layerfs_sandbox::route::place::place;
use layerfs_store::admin::open::args::PgSelection;
use layerfs_store::admin::record::store::StoreRecord;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const CLIENT_PRIVATE: [u8; 32] = [2; 32];
const DAEMON_PRIVATE: [u8; 32] = [1; 32];
const INSTANCE: [u8; 32] = [3; 32];
/// The incarnation of the daemon another process starts in its place.
const LATER: [u8; 32] = [4; 32];
const URL: &str = "postgresql://alice:pw-one@old.test:5432/db";

fn t(text: &str) -> SdkValue {
    SdkValue::text(text)
}

/// Sandbox `s1` with a running daemon of PostgreSQL Store `shop`, started
/// with [`URL`].
struct Fixture {
    root: PathBuf,
    folder: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn setup(url: &str) -> DaemonSetup {
    DaemonSetup {
        listen: "127.0.0.1:0".to_owned(),
        private_key: DAEMON_PRIVATE,
        control_peer: duplex::public_key(&CLIENT_PRIVATE).unwrap(),
        route: KernelRoute::Fuse,
        overlay: "/layerfs/daemon/overlay/template.sqlite".to_owned(),
        mounts: "/layerfs/workspaces".to_owned(),
        command_uid: 1000,
        command_gid: 1000,
        limits: DaemonLimits {
            connections: 8,
            handshake_ms: 1_000,
            cache_bytes: 1 << 20,
            namespaces: 4,
            pager_kib: 1024,
            serial_low_water: 0,
        },
        store: DaemonStore::Postgres {
            url: url.to_owned(),
            schema: "layerfs".to_owned(),
            synchronous_commit: "on".to_owned(),
            authority: StoreAuthority {
                binding: vec![7; 32],
                cursor_key: [9; 32],
            },
        },
        idle_exit: None,
    }
}

/// Where Workspace `w` is mounted.
const POINT: &str = "/layerfs/workspaces/w";

fn fixture() -> Fixture {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let next = NEXT.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("lfs-login-{}-{next}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    private_dir(&root).unwrap();
    layerfs_home::disk::ensure(&root).unwrap();
    let folder = root.join("sandbox").join("s1");
    let run = root.join("run").join("daemon").join("shop");
    let records = discovery::daemon_dir(&folder, "shop");
    for dir in [&records, &run.join("config")] {
        std::fs::create_dir_all(dir).unwrap();
    }
    private_dir(&folder).unwrap();
    let value = SdkValue::map([
        ("name", t("layerfs-0-s1")),
        ("directory", t(run.to_str().unwrap())),
    ]);
    write_record(&records.join("record.json"), &value).unwrap();
    let config = run.join("config").join("daemon.setup");
    std::fs::write(config, setup(URL).encode().unwrap()).unwrap();
    Fixture { root, folder }
}

impl Fixture {
    /// A mount of the Store as `url` and `synchronous_commit` name it now.
    fn host(&self, url: &str, synchronous_commit: &str) -> Host {
        let record = StoreRecord::connected(
            "shop",
            "postgresql://old.test:5432/db",
            "alice",
            "layerfs",
            synchronous_commit,
        )
        .with("binding", SdkValue::Bytes(vec![7; 32]))
        .with("cursor", SdkValue::Bytes(vec![9; 32]));
        // the side that runs the Sandbox keeps the record it was sent
        record.write(&self.root).unwrap();
        Host {
            home: self.root.clone(),
            store: "shop".to_owned(),
            project: "api".to_owned(),
            sandbox: Some("s1".to_owned()),
            store_record: Some(record),
            store_path: None,
            deploy: None,
            postgresql: Some(PgSelection {
                url: Some(url.to_owned()),
                ..PgSelection::default()
            }),
            message: Message::Absent,
            reach_hint: None,
            others: Vec::new(),
        }
    }

    /// Workspace `w` of the daemon, as its mount recorded it at [`POINT`].
    fn record_workspace(&self) {
        let folder = self.folder.join("workspace");
        std::fs::create_dir_all(&folder).unwrap();
        let id = format!("{:064x}", 1);
        let place = ("main", POINT);
        WorkspaceRecord::mounted(id.clone(), Some("w"), ("api", "shop"), place, 1)
            .write(&folder.join(format!("{id}.json")))
            .unwrap();
    }
}

/// A stand-in daemon that listens at `endpoint` until it is [ended](Self::end).
struct StandIn {
    endpoint: SocketAddr,
    over: Arc<AtomicBool>,
    open: Arc<Mutex<Vec<TcpStream>>>,
    accepts: std::thread::JoinHandle<()>,
}

impl StandIn {
    /// Its process ended: nothing listens there, and every connection closed.
    fn end(self) {
        self.over.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.endpoint);
        self.accepts.join().unwrap();
        for stream in self.open.lock().unwrap().iter() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

/// A daemon of incarnation `instance`, started from a file of `sha256`.
fn listening(held: Option<i64>, sha256: [u8; 32], instance: [u8; 32]) -> StandIn {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint: SocketAddr = listener.local_addr().unwrap();
    let (over, open) = (Arc::new(AtomicBool::new(false)), Arc::default());
    let (ends, streams) = (Arc::clone(&over), Arc::clone(&open));
    let accepts = std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            if ends.load(Ordering::SeqCst) {
                return;
            }
            let kept: &Mutex<Vec<TcpStream>> = &streams;
            let closes = stream.try_clone().unwrap();
            kept.lock().unwrap().push(stream.try_clone().unwrap());
            std::thread::spawn(move || {
                serve(stream, held, sha256, instance);
                let _ = closes.shutdown(std::net::Shutdown::Both);
            });
        }
    });
    StandIn {
        endpoint,
        over,
        open,
        accepts,
    }
}

fn serve(stream: TcpStream, held: Option<i64>, sha256: [u8; 32], instance: [u8; 32]) {
    let client = duplex::public_key(&CLIENT_PRIVATE).unwrap();
    let Ok(mut channel) = duplex::accept(stream, &DAEMON_PRIVATE, client) else {
        return;
    };
    while let Ok(bytes) = channel.receive.receive() {
        let Ok(call) = Call::decode(bytes) else { break };
        let reply = match &call.request {
            Request::Status(token) => Reply::Status(Box::new(super::status_drain::held(
                *token,
                POINT.to_owned(),
            ))),
            Request::Hello(_) => Reply::Hello(DaemonStatus {
                instance,
                phase: DaemonPhase::ControlReady,
                store_session: StoreSession::Unknown,
                build: DaemonBuild {
                    stamp: "unknown".to_owned(),
                    sha256,
                },
            }),
            Request::Sdk(sdk) if sdk.method == "sandbox.doctor_workspaces" => match held {
                Some(total) => Reply::Sdk(SdkValue::map([("total", SdkValue::Int(total))])),
                None => Reply::SdkRefused(SdkRefusal {
                    code: "Busy".to_owned(),
                    message: "control registry admission busy".to_owned(),
                    detail: SdkValue::Null,
                }),
            },
            _ => break,
        };
        let answer = Answer { id: call.id, reply }.encode().unwrap();
        if channel.send.send(&answer).is_err() {
            break;
        }
    }
}

/// Other addresses and logins of the Store than [`URL`].
const CHANGED: [&str; 3] = [
    "postgresql://alice:pw-one@new.test:5432/db",
    "postgresql://bob:pw-one@old.test:5432/db",
    "postgresql://alice:pw-two@old.test:5432/db",
];

/// The host environment, running, with a daemon of PostgreSQL Store `shop`
/// started with [`URL`]: a process stands for it, and the stand-in answers
/// for it that it holds `held`.
struct Placed {
    fixture: Fixture,
    process: std::process::Child,
    daemon: Option<StandIn>,
    /// The environment's runtime name, and its daemon's run folder.
    name: String,
    run: PathBuf,
}

/// The daemon's executable: it starts nothing.
const EXECUTABLE: &[u8] = b"#!/bin/sh\nexit 1\n";

impl Placed {
    /// Records that the daemon runs as `process` and stand-in `daemon` of
    /// incarnation `instance`, started with `url`; `port` is what its record
    /// says when not where it listens.
    fn record(&self, url: &str, instance: [u8; 32], port: Option<u16>) {
        let config = self.run.join("config").join("daemon.setup");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(config, setup(url).encode().unwrap()).unwrap();
        let seen = layerfs_os::process::LocalProcess::observe(self.process.id()).unwrap();
        let endpoint = self.daemon.as_ref().unwrap().endpoint;
        let record = DaemonRecord::local(Local {
            platform: platform().to_owned(),
            name: self.name.clone(),
            container: "ab".repeat(32),
            runtime: "process",
            uid: layerfs_home::lock::flock::euid(),
            gid: layerfs_home::lock::flock::egid(),
            directory: self.run.display().to_string(),
            port: Some(port.unwrap_or(endpoint.port())),
            process: Some((seen.pid, seen.start, format!("{:032x}", seen.boot.unwrap()))),
            image: "local".to_owned(),
            labels: Vec::new(),
            network: None,
        });
        let records = discovery::daemon_dir(&self.fixture.folder, "shop");
        private_dir(records.parent().unwrap()).unwrap();
        private_dir(&records).unwrap();
        let peer = duplex::public_key(&DAEMON_PRIVATE).unwrap();
        layerfs_home::secret::keys::save_daemon_keys(
            &records,
            &SdkValue::map([
                ("endpoint", t(&endpoint.to_string())),
                ("secret", SdkValue::Bytes(CLIENT_PRIVATE.to_vec())),
                ("peer", SdkValue::Bytes(peer.to_vec())),
                ("instance", SdkValue::Bytes(instance.to_vec())),
            ]),
        )
        .unwrap();
        let record = record.of_store("shop", 4).to_record();
        write_record(&records.join("record.json"), &record).unwrap();
    }

    /// The daemon ends, and another process starts one with `url` in its
    /// place and mounts Workspace `w` on it.
    fn replaced(&mut self, url: &str) {
        self.daemon.take().unwrap().end();
        let _ = self.process.kill();
        let _ = self.process.wait();
        self.process = sleep();
        self.daemon = Some(listening(Some(1), sha256(), LATER));
        self.record(url, LATER, None);
        self.fixture.record_workspace();
    }

    /// Whether the daemon runs, with Workspace `w`.
    fn serves_w(&mut self) -> bool {
        let folder = &self.fixture.folder;
        self.process.try_wait().unwrap().is_none()
            && discovery::recorded_instance(folder, "shop") == Some(LATER)
            && discovery::workspaces(folder).unwrap().len() == 1
    }
}

fn sleep() -> std::process::Child {
    let mut sleep = std::process::Command::new("/bin/sleep");
    sleep.arg("60").spawn().unwrap()
}

fn sha256() -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(EXECUTABLE).into()
}

fn platform() -> &'static str {
    match cfg!(target_os = "linux") {
        true => "linux",
        false => "mac",
    }
}

impl Drop for Placed {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// `None` where the process Sandbox cannot run.
fn placed(held: i64, port: Option<u16>) -> Option<(Placed, Deploy)> {
    if nix::unistd::geteuid().is_root() || nix::unistd::getegid().as_raw() == 0 {
        eprintln!("NOT_RUN: the process Sandbox requires a non-root command identity");
        return None;
    }
    let mut fixture = fixture();
    let runs = fixture.root.join("runs");
    std::fs::create_dir(&runs).unwrap();
    let executable = fixture.root.join("test-daemon");
    std::fs::write(&executable, EXECUTABLE).unwrap();
    let deploy = Deploy {
        sandbox: Some("process".to_owned()),
        local_dir: Some(runs.display().to_string()),
        daemon: Some(executable.display().to_string()),
        ..Deploy::default()
    };
    fixture.folder = fixture.root.join("sandbox").join("host");
    private_dir(&fixture.folder).unwrap();
    let host = Host {
        sandbox: Some("host".to_owned()),
        deploy: Some(deploy.clone()),
        ..fixture.host(URL, "on")
    };
    let start = layerfs_sandbox::lifecycle::boot::start;
    drop(start((&host, platform(), None), &fixture.folder).unwrap());
    let environment = discovery::started(&fixture.folder).unwrap().unwrap();
    let name = environment.name().unwrap().to_owned();
    let placed = Placed {
        run: runs.join(&name).join("daemon").join("shop"),
        name,
        fixture,
        process: sleep(),
        daemon: Some(listening(Some(held), sha256(), INSTANCE)),
    };
    placed.record(URL, INSTANCE, port);
    Some((placed, deploy))
}

/// A mount that carries another address, login or setting than the running
/// daemon was started with (a record of an earlier build, or one changed by
/// hand) uses that daemon as it is, `force` or not, and asks no server: an
/// address nothing listens on is not dialled, and nothing is ended or
/// started.
#[test]
fn a_mount_uses_the_running_daemon_and_asks_no_server() {
    let nothing = TcpListener::bind("127.0.0.1:0").unwrap();
    let closed = nothing.local_addr().unwrap();
    drop(nothing);
    let unreached = format!("postgresql://alice:pw-one@{closed}/db");
    for (held, url, sync, force) in [
        (0, unreached.as_str(), "on", false),
        (1, unreached.as_str(), "on", true),
        (0, CHANGED[2], "local", false),
    ] {
        let Some((mut placed, deploy)) = placed(held, None) else {
            return;
        };
        let host = |url: &str, sync: &str| Host {
            sandbox: Some("host".to_owned()),
            deploy: Some(deploy.clone()),
            ..placed.fixture.host(url, sync)
        };
        if held > 0 {
            placed.fixture.record_workspace();
        }
        let (state, started) = place(&host(url, sync), 4, force).unwrap();
        assert!(!started, "the daemon that runs is used");
        assert_eq!(state.controls.dial().instance, INSTANCE);
        // it, its records and what it holds are as they were
        let folder = &placed.fixture.folder;
        assert!(discovery::daemon_record(folder, "shop").unwrap().is_some());
        let left = discovery::workspaces(folder).unwrap().len();
        assert_eq!(left, usize::from(held > 0));
        assert!(placed.process.try_wait().unwrap().is_none(), "it was ended");
    }
}

/// A daemon of an older build, which this mount would replace (one that
/// holds none, or `force`), is not ended while the server the mount names
/// is not reached: the refusal says so and that one runs, and the same
/// daemon is used once its record is this build's again.
#[test]
fn an_older_daemon_is_not_ended_for_a_server_not_reached() {
    let nothing = TcpListener::bind("127.0.0.1:0").unwrap();
    let closed = nothing.local_addr().unwrap();
    drop(nothing);
    let unreached = format!("postgresql://alice:pw-one@{closed}/db");
    for (held, force) in [(0, false), (1, true)] {
        let Some((mut placed, deploy)) = placed(held, None) else {
            return;
        };
        let host = |url: &str, sync: &str| Host {
            sandbox: Some("host".to_owned()),
            deploy: Some(deploy.clone()),
            ..placed.fixture.host(url, sync)
        };
        if held > 0 {
            placed.fixture.record_workspace();
        }
        let folder = &placed.fixture.folder;
        let file = discovery::daemon_dir(folder, "shop").join("record.json");
        let record = layerfs_home::disk::read_record(&file).unwrap().unwrap();
        let older =
            layerfs_home::disk::with_field(record.clone(), "mount_protocol", SdkValue::Null);
        write_record(&file, &older).unwrap();
        let Err(refusal) = place(&host(&unreached, "on"), 4, force) else {
            panic!("a daemon was started for a server nothing reaches");
        };
        assert_eq!(refusal.code, "Unavailable", "{refusal:?}");
        let said = "cannot reach PostgreSQL Store shop's server";
        assert!(refusal.message.contains(said), "{refusal:?}");
        assert!(refusal.message.contains("nothing was ended"), "{refusal:?}");
        assert!(refusal.detail.get_bool("daemon"), "{refusal:?}");
        let shown = format!("{refusal:?}");
        assert!(!shown.contains("pw-one") && !shown.contains("alice"));
        // it, its records and what it holds are as they were
        assert!(discovery::daemon_record(folder, "shop").unwrap().is_some());
        let left = discovery::workspaces(folder).unwrap().len();
        assert_eq!(left, usize::from(held > 0));
        write_record(&file, &record).unwrap();
        let (_, started) = place(&host(URL, "on"), 4, false).unwrap();
        assert!(
            !started,
            "the daemon that runs is used, and no server asked"
        );
        assert!(placed.process.try_wait().unwrap().is_none(), "it was ended");
    }
}

/// A daemon whose process cannot be read (here a record no reopen admits)
/// is not ended, and the refusal says that one runs.
#[test]
fn a_daemon_that_could_not_be_ended_says_that_it_runs() {
    let Some((mut placed, deploy)) = placed(0, Some(0)) else {
        return;
    };
    let host = Host {
        sandbox: Some("host".to_owned()),
        deploy: Some(deploy),
        ..placed.fixture.host(CHANGED[0], "on")
    };
    let reclaim = layerfs_sandbox::lifecycle::serve::reclaim_daemon;
    let refusal = reclaim(&host, "shop").unwrap_err();
    assert_eq!(refusal.code, "Busy", "{refusal:?}");
    assert!(refusal.detail.get_bool("daemon"), "{refusal:?}");
    assert_eq!(refusal.detail.get("placed"), None, "retired: {refusal:?}");
    assert!(placed.process.try_wait().unwrap().is_none());
}

/// A process that lives long (a worker, a server) reached the Store's daemon
/// once. Another process then found that one gone and started another, which holds Workspace `w`. What the first
/// process knew says nothing of that one: its next mount is on it, and its
/// `sandbox remove` is refused for `w`.
#[test]
fn a_daemon_another_process_started_is_used_and_not_ended() {
    // started with another login (an earlier build's record) or the same
    for url in [CHANGED[2], URL] {
        let Some((mut placed, deploy)) = placed(0, None) else {
            return;
        };
        let host = |placed: &Placed, url: &str| Host {
            sandbox: Some("host".to_owned()),
            deploy: Some(deploy.clone()),
            ..placed.fixture.host(url, "on")
        };
        let (reached, started) = place(&host(&placed, URL), 4, false).unwrap();
        assert!(!started && reached.controls.dial().instance == INSTANCE);
        placed.replaced(url);

        let (now, started) = place(&host(&placed, url), 4, false).unwrap();
        assert!(!started && now.controls.dial().instance == LATER);
        assert!(
            discovery::workspace_token(&now, POINT).unwrap().is_some(),
            "`w` is known to be there"
        );
        assert!(placed.serves_w());
    }
}

/// The same for a call that asks no daemon whether it runs (a status, a
/// Commit, an unmount): it is given the one that is recorded.
#[test]
fn a_call_is_given_the_daemon_another_process_started() {
    let Some((mut placed, deploy)) = placed(0, None) else {
        return;
    };
    let host = Host {
        sandbox: Some("host".to_owned()),
        deploy: Some(deploy),
        ..placed.fixture.host(URL, "on")
    };
    let sandbox = layerfs_sandbox::lifecycle::registry::sandbox;
    let first = sandbox(&host).unwrap();
    assert!(Arc::ptr_eq(&first, &sandbox(&host).unwrap()), "it is kept");
    placed.replaced(URL);
    let now = sandbox(&host).unwrap();
    assert_eq!(now.controls.dial().instance, LATER);
    assert!(discovery::workspace_token(&now, POINT).unwrap().is_some());
}

/// The same before `sandbox remove`, which reads what each daemon holds.
#[test]
fn a_remove_asks_the_daemon_another_process_started() {
    let Some((mut placed, deploy)) = placed(0, None) else {
        return;
    };
    let host = Host {
        sandbox: Some("host".to_owned()),
        deploy: Some(deploy),
        ..placed.fixture.host(URL, "on")
    };
    place(&host, 4, false).unwrap();
    placed.replaced(URL);
    let close = layerfs_sandbox::lifecycle::serve::close;
    let refusal = close(&host, false, &[], &super::capacity_read::NoDrain).unwrap_err();
    assert_eq!(refusal.code, "MountsActive", "{refusal:?}");
    assert!(placed.serves_w());
}
