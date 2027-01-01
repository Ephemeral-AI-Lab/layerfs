//! A PostgreSQL Store's running daemon dials what it was started with; once
//! `store connect` changes the Store's address, user or password, the next
//! mount must not use it (Ephemeral-AI-Lab/layerfs#1277). One that holds no
//! Workspace is ended, and one that holds some refuses the mount in plain
//! words unless `force`. What it holds is asked of the daemon too, since a
//! mount that could not be released is recorded nowhere. Neither address nor
//! login is ever shown.
//!
//! A daemon is ended only once the server the mount names is reached, and
//! only on what the records say now: a process that reached an earlier daemon
//! of the Store takes the one another process started since for what it is.
//!
//! No server and no daemon runs: a stand-in on a loopback port answers what
//! it holds, and a `sleep` stands for its process. A placement that does end
//! a daemon and starts another is layerfs-api's `postgres` `changed_login`,
//! with real daemons and a server.
use layerfs_home::disk::{private_dir, write_record};
use layerfs_protocol::daemon::{Answer, Call, DaemonBuild, DaemonPhase, DaemonStatus};
use layerfs_protocol::daemon::{Reply, Request, StoreSession};
use layerfs_protocol::duplex;
use layerfs_protocol::provision::daemon_setup::{DaemonLimits, DaemonSetup, KernelRoute};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_protocol::{DaemonStore, StoreAuthority};
use layerfs_sandbox::record::{discovery, DaemonRecord, Local, WorkspaceRecord};
use layerfs_sandbox::route::daemon::channel::pool::{Controls, Dial};
use layerfs_sandbox::route::machine::{Deploy, Host, Message};
use layerfs_sandbox::route::place::{dials_this, place, OTHER_LOGIN, PLACED};
use layerfs_store::admin::open::args::PgSelection;
use layerfs_store::admin::record::store::StoreRecord;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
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

/// A daemon that says it holds `held` Workspaces; `None` refuses to say.
fn daemon(held: Option<i64>) -> Controls {
    let endpoint = listening(held, [0; 32], INSTANCE).endpoint;
    let dial = || Dial {
        endpoint,
        secret: CLIENT_PRIVATE,
        peer: duplex::public_key(&DAEMON_PRIVATE).unwrap(),
        instance: INSTANCE,
    };
    Controls::new(dial().open().unwrap(), dial())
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

/// The addresses and logins `store connect` can change it to.
const CHANGED: [&str; 3] = [
    "postgresql://alice:pw-one@new.test:5432/db",
    "postgresql://bob:pw-one@old.test:5432/db",
    "postgresql://alice:pw-two@old.test:5432/db",
];

fn asked(
    fixture: &Fixture,
    (url, sync): (&str, &str),
    held: Option<i64>,
    force: bool,
) -> Result<bool, SdkRefusal> {
    let host = fixture.host(url, sync);
    dials_this(&host, &fixture.folder, &daemon(held), force)
}

fn refused(answer: Result<bool, SdkRefusal>) -> SdkRefusal {
    let refusal = answer.unwrap_err();
    assert_eq!(refusal.code, "Unavailable", "{refusal:?}");
    assert!(refusal.detail.get_bool(OTHER_LOGIN), "{refusal:?}");
    assert!(refusal.detail.get_bool("daemon"), "{refusal:?}");
    let shown = format!("{refusal:?}");
    for secret in ["pw-one", "pw-two", "alice", "bob", "old.test", "new.test"] {
        assert!(!shown.contains(secret), "{secret} is shown");
    }
    refusal
}

#[test]
fn a_daemon_started_with_what_the_mount_carries_is_used() {
    let fixture = fixture();
    fixture.record_workspace();
    for force in [false, true] {
        // nothing is asked of it: this one would refuse to say
        assert!(asked(&fixture, (URL, "on"), None, force).unwrap());
    }
}

#[test]
fn an_idle_daemon_of_an_earlier_address_or_login_is_ended() {
    let fixture = fixture();
    for url in CHANGED {
        assert!(!asked(&fixture, (url, "on"), Some(0), false).unwrap());
    }
}

#[test]
fn one_that_holds_workspaces_refuses_the_mount_unless_forced() {
    let fixture = fixture();
    fixture.record_workspace();
    for url in CHANGED {
        let refusal = refused(asked(&fixture, (url, "on"), Some(1), false));
        assert!(refusal.message.contains("s1:w"), "{refusal:?}");
        assert!(refusal.message.contains("--force"), "{refusal:?}");
        let next = refusal.detail.get("next").unwrap();
        let named = SdkValue::List(vec![t("s1:w")]);
        assert_eq!(next.get("workspaces"), Some(&named));
        assert!(!asked(&fixture, (url, "on"), Some(1), true).unwrap());
    }
}

/// A Workspace bound and recorded nowhere, or a daemon that does not say:
/// neither is idle.
#[test]
fn only_a_daemon_that_says_it_holds_none_is_idle() {
    let fixture = fixture();
    for held in [Some(1), None] {
        refused(asked(&fixture, (CHANGED[0], "on"), held, false));
        assert!(!asked(&fixture, (CHANGED[0], "on"), held, true).unwrap());
    }
}

/// Another `synchronous_commit` alone still reaches the Store: an idle
/// daemon is replaced, one in use is kept, `force` or not.
#[test]
fn another_setting_alone_refuses_nothing() {
    let fixture = fixture();
    assert!(!asked(&fixture, (URL, "local"), Some(0), false).unwrap());
    fixture.record_workspace();
    for force in [false, true] {
        assert!(asked(&fixture, (URL, "local"), Some(1), force).unwrap());
    }
}

/// What it was started with cannot be read: nothing says otherwise.
#[test]
fn a_daemon_whose_setup_cannot_be_read_is_used() {
    let fixture = fixture();
    let run = fixture.root.join("run").join("daemon").join("shop");
    let config: &Path = &run.join("config").join("daemon.setup");
    std::fs::write(config, b"another build's").unwrap();
    assert!(asked(&fixture, (CHANGED[0], "on"), Some(0), false).unwrap());
}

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
    let mut host = fixture.host(URL, "on");
    host.sandbox = Some("host".to_owned());
    host.deploy = Some(deploy.clone());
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

/// An address nothing listens on ends no daemon: not an idle one, not one in
/// use that `force` would end, and not one of another setting alone. An
/// ordinary mount asks no server.
#[test]
fn an_address_not_reached_ends_no_daemon_forced_or_not() {
    let nothing = TcpListener::bind("127.0.0.1:0").unwrap();
    let closed = nothing.local_addr().unwrap();
    drop(nothing);
    let unreached = format!("postgresql://alice:pw-one@{closed}/db");
    for (held, url, sync, force, older) in [
        (0, unreached.as_str(), "on", false, false),
        (1, unreached.as_str(), "on", true, false),
        // the server of [`URL`] is a name nothing resolves
        (0, URL, "local", false, false),
        // a daemon of an older build, which this mount would replace
        (0, unreached.as_str(), "on", false, true),
        (1, unreached.as_str(), "on", true, true),
    ] {
        let Some((mut placed, deploy)) = placed(held, None) else {
            return;
        };
        let host = |url: &str, sync: &str| {
            let mut host = placed.fixture.host(url, sync);
            host.sandbox = Some("host".to_owned());
            host.deploy = Some(deploy.clone());
            host
        };
        let (_, started) = place(&host(URL, "on"), 4, false).unwrap();
        assert!(
            !started,
            "the daemon that runs is used, and no server asked"
        );
        if held > 0 {
            placed.fixture.record_workspace();
        }
        let folder = &placed.fixture.folder;
        let file = discovery::daemon_dir(folder, "shop").join("record.json");
        let record = layerfs_home::disk::read_record(&file).unwrap().unwrap();
        if older {
            let record = record.clone();
            let record = layerfs_home::disk::with_field(record, "mount_protocol", SdkValue::Null);
            write_record(&file, &record).unwrap();
        }
        let Err(refusal) = place(&host(url, sync), 4, force) else {
            panic!("a daemon was started for a server nothing reaches");
        };
        assert_eq!(refusal.code, "Unavailable", "{refusal:?}");
        let said = "cannot reach PostgreSQL Store shop's server";
        assert!(refusal.message.contains(said), "{refusal:?}");
        assert!(refusal.message.contains("nothing was ended"), "{refusal:?}");
        // one runs, and it is not said to dial what the mount carried
        assert!(refusal.detail.get_bool("daemon"), "{refusal:?}");
        assert!(!refusal.detail.get_bool(PLACED), "{refusal:?}");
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
/// is not ended, and the refusal says that one runs, not what it dials.
#[test]
fn a_daemon_that_could_not_be_ended_is_not_said_to_be_placed() {
    let Some((mut placed, deploy)) = placed(0, Some(0)) else {
        return;
    };
    let mut host = placed.fixture.host(CHANGED[0], "on");
    host.sandbox = Some("host".to_owned());
    host.deploy = Some(deploy);
    let reclaim = layerfs_sandbox::lifecycle::serve::reclaim_daemon;
    let refusal = reclaim(&host, "shop").unwrap_err();
    assert_eq!(refusal.code, "Busy", "{refusal:?}");
    assert!(refusal.detail.get_bool("daemon"), "{refusal:?}");
    assert!(!refusal.detail.get_bool(PLACED), "{refusal:?}");
    assert!(placed.process.try_wait().unwrap().is_none());
}

/// A process that lives long (a worker, a server) reached the Store's daemon
/// once. Another process then found that one gone, or dialling an earlier
/// login, and started another, which holds Workspace `w`. What the first
/// process knew says nothing of that one: its next mount is on it, and its
/// `sandbox remove` is refused for `w`.
#[test]
fn a_daemon_another_process_started_is_used_and_not_ended() {
    // `store connect` changed the login; the daemon had ended by itself
    for url in [CHANGED[2], URL] {
        let Some((mut placed, deploy)) = placed(0, None) else {
            return;
        };
        let host = |placed: &Placed, url: &str| {
            let mut host = placed.fixture.host(url, "on");
            host.sandbox = Some("host".to_owned());
            host.deploy = Some(deploy.clone());
            host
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
    let mut host = placed.fixture.host(URL, "on");
    host.sandbox = Some("host".to_owned());
    host.deploy = Some(deploy);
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
    let mut host = placed.fixture.host(URL, "on");
    host.sandbox = Some("host".to_owned());
    host.deploy = Some(deploy);
    place(&host, 4, false).unwrap();
    placed.replaced(URL);
    let close = layerfs_sandbox::lifecycle::serve::close;
    let refusal = close(&host, false, &[], &super::capacity_read::NoDrain).unwrap_err();
    assert_eq!(refusal.code, "MountsActive", "{refusal:?}");
    assert!(placed.serves_w());
}
