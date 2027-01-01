//! Hello observes a stale SQLite Store and a PostgreSQL session that
//! reopens after idle connections close. Runs in a privileged Linux container.
//!
//! Each case starts the real `layerfs-daemon` executable (its path from
//! `LAYERFS_DAEMON_EXE`, else beside this test's own build folder; NOT_RUN
//! without one) on the NFS route, which needs no FUSE device (the PostgreSQL
//! case mounts, on the FUSE route, so it runs with `--mount`), waits for
//! `ControlReady`, breaks its Store session as the field reports it broke,
//! makes the daemon use its Store once (a Mount), and probes the daemon as
//! the doctor does, from a home whose saved keys name it:
//!
//! - stale: the Store file is replaced under the running daemon (a new
//!   inode at its path), so its next transaction is `StaleStore`;
//! - idle PostgreSQL disconnect (needs `LAYERFS_TEST_POSTGRES_URL`): the
//!   relay drops the idle connections. The next Mount opens a fresh
//!   connection and Hello still answers Open.

#![cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "../../../../../engine/crates/layerfs-daemon/tests/support/install/host.rs"]
mod host;
#[path = "../support/postgres_url.rs"]
mod postgres_url;

use layerfs_history::{BranchId, WorkspaceId};
use layerfs_home::disk::{paths, private_dir, write_entity, write_record};
use layerfs_inspect::doctor::probe::{budget, daemon, Options, Probe};
use layerfs_inspect::doctor::verdict::Status;
use layerfs_inspect::node::kind::{Id, Kind};
use layerfs_inspect::node::Node;
use layerfs_protocol::daemon::{
    Answer, Call, DaemonPhase, HelloRequest, Reply, Request, StoreSession,
};
use layerfs_protocol::duplex::{self, Connection};
use layerfs_protocol::provision::daemon_setup::{DaemonLimits, DaemonSetup};
use layerfs_protocol::sdk::SdkValue;
use layerfs_protocol::{DaemonStore, KernelRoute, StoreAuthority};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const CLIENT_PRIVATE: [u8; 32] = [81; 32];
const SERVER_PRIVATE: [u8; 32] = [82; 32];
const BINDING: &[u8] = b"doctor-store-session";
const CURSOR: [u8; 32] = [57; 32];

fn t(text: &str) -> SdkValue {
    SdkValue::text(text)
}

/// The daemon executable, when one is built.
fn executable() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("LAYERFS_DAEMON_EXE") {
        return Some(PathBuf::from(path));
    }
    // <target>/<profile>/deps/<this test> -> <target>/<profile>/layerfs-daemon
    let exe = std::env::current_exe().ok()?;
    let beside = exe.parent()?.parent()?.join("layerfs-daemon");
    beside.is_file().then_some(beside)
}

fn private(path: &Path) {
    fs::create_dir_all(path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn directory(label: &str) -> PathBuf {
    let directory = std::env::temp_dir().join(format!(
        "doctor-store-session-{label}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&directory);
    private(&directory);
    directory
}

/// A setup on the NFS route serving `store`.
fn setup(directory: &Path, store: DaemonStore) -> DaemonSetup {
    let mounts = directory.join("mounts");
    private(&mounts);
    let identity = fs::metadata(directory).unwrap();
    let command_id = |id| if id == 0 { 65534 } else { id };
    DaemonSetup {
        listen: "127.0.0.1:0".into(),
        private_key: SERVER_PRIVATE,
        control_peer: duplex::public_key(&CLIENT_PRIVATE).unwrap(),
        route: KernelRoute::Nfs,
        overlay: directory
            .join("overlay/template.sqlite")
            .display()
            .to_string(),
        mounts: mounts.display().to_string(),
        command_uid: command_id(identity.uid()),
        command_gid: command_id(identity.gid()),
        limits: DaemonLimits {
            connections: 8,
            handshake_ms: 10_000,
            cache_bytes: 1024 * 1024,
            namespaces: 16,
            pager_kib: 1024,
            serial_low_water: 256,
        },
        store,
        idle_exit: None,
    }
}

/// One running daemon, killed on drop.
struct Launched {
    child: Child,
    address: SocketAddr,
    directory: PathBuf,
}

impl Drop for Launched {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.directory);
    }
}

/// Starts `exe` with `setup` and waits for its listener line.
fn launch(exe: &Path, directory: &Path, setup: &DaemonSetup) -> Launched {
    let config = directory.join("config");
    private(&config);
    let config = config.join("daemon.setup");
    fs::write(&config, setup.encode().unwrap()).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    let log = directory.join("daemon.log");
    let mut child = Command::new(exe)
        .arg("--config")
        .arg(&config)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(File::create(&log).unwrap()))
        .spawn()
        .expect("spawn layerfs-daemon");
    let stdout = child.stdout.take().unwrap();
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut line = String::new();
        let read = BufReader::new(stdout).read_line(&mut line).map(|_| line);
        let _ = send.send(read);
    });
    let address = match receive.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(line)) if line.starts_with("LAYERFS_DAEMON_LISTEN ") => line
            ["LAYERFS_DAEMON_LISTEN ".len()..]
            .trim()
            .parse()
            .unwrap(),
        other => panic!(
            "the daemon reported no listener ({other:?}); log:\n{}",
            fs::read_to_string(&log).unwrap_or_default()
        ),
    };
    Launched {
        child,
        address,
        directory: directory.to_owned(),
    }
}

fn exchange(connection: &mut Connection, id: u64, request: Request) -> Reply {
    let call = Call { id, request };
    connection.send.send(&call.encode().unwrap()).unwrap();
    Answer::decode(connection.receive.receive().unwrap())
        .unwrap()
        .reply
}

/// An authenticated control session that saw `ControlReady`, and the
/// daemon's instance.
fn control(address: SocketAddr) -> (Connection, [u8; 32]) {
    let stream = TcpStream::connect_timeout(&address, Duration::from_secs(2)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let server = duplex::public_key(&SERVER_PRIVATE).unwrap();
    let mut connection = duplex::initiate(stream, &CLIENT_PRIVATE, server).unwrap();
    let hello = Request::Hello(HelloRequest {
        expected_instance: None,
        wait_for_store: true,
    });
    match exchange(&mut connection, 1, hello) {
        Reply::Hello(status) if status.phase == DaemonPhase::ControlReady => {
            (connection, status.instance)
        }
        other => panic!("the daemon is not ready: {other:?}"),
    }
}

/// A home whose Sandbox `sb` on the host machine has a daemon of Store `s`
/// at `address` with `instance`.
fn home(directory: &Path, address: SocketAddr, instance: [u8; 32]) -> PathBuf {
    let home = directory.join("home");
    private_dir(&home).unwrap();
    write_record(
        &home.join("layerfs.json"),
        &SdkValue::map([
            ("layout", SdkValue::Int(3)),
            ("id", t("0123456789abcdef0123456789abcdef")),
        ]),
    )
    .unwrap();
    write_entity(
        &paths::sandbox_record(&home, "sb"),
        &SdkValue::map([
            ("layout", SdkValue::Int(5)),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("id", t("sb")),
            (
                "daemons",
                SdkValue::List(vec![SdkValue::map([
                    ("store", t("s")),
                    ("state", t("started")),
                ])]),
            ),
        ]),
    )
    .unwrap();
    let folder = paths::sandbox_dir(&home, "sb").join("daemon").join("s");
    private_dir(folder.parent().unwrap()).unwrap();
    private_dir(&folder).unwrap();
    write_record(
        &folder.join("control.json"),
        &SdkValue::map([
            ("endpoint", t(&address.to_string())),
            ("secret", SdkValue::Bytes(CLIENT_PRIVATE.to_vec())),
            (
                "peer",
                SdkValue::Bytes(duplex::public_key(&SERVER_PRIVATE).unwrap().to_vec()),
            ),
            ("instance", SdkValue::Bytes(instance.to_vec())),
        ]),
    )
    .unwrap();
    home
}

/// The daemon's Store used once: a Mount of a new Workspace on `branch`,
/// which its broken session refuses.
fn mount(connection: &mut Connection, branch: BranchId) -> Reply {
    let workspace = WorkspaceId::from_authority([58; 32]).unwrap();
    exchange(
        connection,
        2,
        Request::Mount {
            workspace,
            target: layerfs_protocol::daemon::BindTarget::Id(branch),
            place: layerfs_protocol::daemon::MountPlace::default(),
            options: layerfs_protocol::daemon::MountOptions::default(),
        },
    )
}

/// The daemon probe's verdict on `daemon:sb/s` in `home`: its Store
/// session, with no remedy and a reason.
fn session(home: &Path, word: &str) {
    let node = Node::new(Id::new(Kind::Daemon, "sb/s"));
    let options = Options::default();
    let verdict = daemon::probe(&Probe {
        home,
        node: &node,
        options: &options,
        deadline: Instant::now() + budget(Kind::Daemon),
    });
    assert_eq!(verdict.status, Status::Error, "{verdict:?}");
    assert_eq!(verdict.check, Some("daemon.store_session"), "{verdict:?}");
    assert_eq!(
        verdict.evidence.get_text("session"),
        Some(word),
        "{verdict:?}"
    );
    assert!(verdict.remedy.is_none() && verdict.no_fix_reason.is_some());
    println!("DOCTOR_STORE_SESSION session={word} check=daemon.store_session");
}

#[test]
fn a_store_replaced_under_its_daemon_is_a_stale_session() {
    let Some(exe) = executable() else {
        eprintln!("NOT_RUN: no layerfs-daemon executable (set LAYERFS_DAEMON_EXE)");
        return;
    };
    let directory = directory("stale");
    let stores = directory.join("store");
    private(&stores);
    let file = stores.join("store.sqlite");
    let fixture = host::Fixture::new("doctor-stale", file.to_str());
    fs::copy(&fixture.project.store.path, &file).unwrap();
    let mut manifest = fixture.project.manifest.clone();
    manifest.daemon_sqlite = Some("3.50.4".to_owned());
    fixture.cleanup();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    let branch = BranchId::from_bytes(manifest.branch).unwrap();
    let store = DaemonStore::Sqlite {
        locator: manifest.locator.clone(),
        install: Some(manifest),
    };
    let launched = launch(&exe, &directory, &setup(&directory, store));
    let (mut connection, instance) = control(launched.address);
    // a new inode at the Store's path: the daemon's next transaction is
    // `StaleStore`
    let copy = stores.join("store.sqlite.copy");
    fs::copy(&file, &copy).unwrap();
    fs::rename(&copy, &file).unwrap();
    let refused = mount(&mut connection, branch);
    assert!(matches!(refused, Reply::Refused(_)), "{refused:?}");
    let home = home(&directory, launched.address, instance);
    session(&home, "stale");
}

/// A loopback relay to `upstream` whose connections the test can drop.
struct Relay {
    address: SocketAddr,
    open: Arc<Mutex<Vec<TcpStream>>>,
}

impl Relay {
    fn start(upstream: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let open = Arc::new(Mutex::new(Vec::new()));
        let kept = open.clone();
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let Ok(client) = client else { return };
                let Ok(server) = TcpStream::connect(upstream) else {
                    continue;
                };
                let mut held = kept.lock().unwrap();
                held.push(client.try_clone().unwrap());
                held.push(server.try_clone().unwrap());
                drop(held);
                pipe(client.try_clone().unwrap(), server.try_clone().unwrap());
                pipe(server, client);
            }
        });
        Relay { address, open }
    }

    /// Drops every connection, as a server that ends idle backends does.
    fn cut(&self) {
        for stream in self.open.lock().unwrap().drain(..) {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

fn pipe(mut from: TcpStream, mut to: TcpStream) {
    std::thread::spawn(move || {
        let mut buffer = [0u8; 16 * 1024];
        while let Ok(read) = from.read(&mut buffer) {
            if read == 0 || to.write_all(&buffer[..read]).is_err() {
                break;
            }
        }
        let _ = to.shutdown(Shutdown::Both);
    });
}

/// `url` with its host and port replaced by `address`.
fn through(url: &str, address: SocketAddr) -> (String, SocketAddr) {
    let (scheme, rest) = url.split_once("://").expect("a URL");
    let (login, rest) = match rest.rsplit_once('@') {
        Some((login, rest)) => (format!("{login}@"), rest),
        None => (String::new(), rest),
    };
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let (host, tail) = rest.split_at(end);
    let host = match host.contains(':') {
        true => host.to_owned(),
        false => format!("{host}:5432"),
    };
    let upstream = std::net::ToSocketAddrs::to_socket_addrs(&host)
        .unwrap()
        .next()
        .unwrap();
    (format!("{scheme}://{login}{address}{tail}"), upstream)
}

#[test]
fn postgresql_reopens_after_idle_connections_end() {
    use layerfs_history::{ForkRequest, ForkSource, HistoryCatalog, HistoryCatalogConfig};
    use layerfs_history::{HistoryName, LayerStackId};
    use layerfs_persistence::{PostgresHandles, PostgresSelection};
    use layerfs_storage::{Storage, StoragePolicy};
    let Ok(url) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return;
    };
    // the relay takes the server's place in a URL: libpq keywords are read
    // as the same URL
    let url = postgres_url::as_url(&url);
    let Some(exe) = executable() else {
        eprintln!("NOT_RUN: no layerfs-daemon executable (set LAYERFS_DAEMON_EXE)");
        return;
    };
    let directory = directory("postgres-reopen");
    let source = directory.join("source");
    private(&source);
    fs::write(source.join("file"), b"747\n").unwrap();
    let schema = format!("lfs_doctor_ss_{}", std::process::id());
    let selection = PostgresSelection::new(&url, &schema);
    let catalog = HistoryCatalogConfig {
        binding_key: BINDING.to_vec(),
        cursor_key: CURSOR,
        incarnation: 1,
    };
    let handles =
        PostgresHandles::create(&selection, StoragePolicy::frozen_default(), &catalog).unwrap();
    let storage = Storage::new(handles.storage.clone()).unwrap();
    let initialized = layerfs_telemetry::timer::Timing::disabled("doctor.init", |timing| {
        layerfs_project::init(
            &storage,
            &handles.history,
            layerfs_project::InitRequest {
                source: &source,
                acquisition: &handles.acquisition,
                stack: LayerStackId::from_authority([23; 16]),
                name: HistoryName::new("project").unwrap(),
                scope_seed: [31; 32],
                deadline: Instant::now() + Duration::from_secs(30),
            },
            timing,
        )
    })
    .0
    .unwrap();
    let branch = BranchId::from_authority([24; 16]);
    handles
        .history
        .fork(&ForkRequest {
            stack: initialized.stack.id,
            branch,
            name: HistoryName::new("main").unwrap(),
            source: ForkSource::Layer(initialized.stack.head_layer),
        })
        .unwrap();
    drop(storage);
    drop(handles);
    let home_settings = layerfs_store::admin::open::args::PgSelection {
        url: Some(url.clone()),
        schema: Some(schema.clone()),
        synchronous_commit: Some("local".to_owned()),
    };
    let record = layerfs_store::admin::record::store::StoreRecord::from_record(
        "s",
        SdkValue::map([("binding", SdkValue::Bytes(BINDING.to_vec()))]),
    );
    let checked = layerfs_store::backend::postgresql::check::check_before(
        &record,
        &home_settings,
        Instant::now() + Duration::from_secs(5),
    )
    .unwrap();
    assert!(checked.get_text("server_version").is_some(), "{checked:?}");
    let (_, upstream) = through(&url, "127.0.0.1:1".parse().unwrap());
    let relay = Relay::start(upstream);
    let (relayed, _) = through(&url, relay.address);
    let store = DaemonStore::Postgres {
        url: relayed,
        schema,
        synchronous_commit: "local".to_owned(),
        authority: StoreAuthority {
            binding: BINDING.to_vec(),
            cursor_key: CURSOR,
        },
    };
    let mut setup = setup(&directory, store);
    // this Mount succeeds, so it does mount; its commands enter the mount home
    setup.route = KernelRoute::Fuse;
    fs::set_permissions(&setup.mounts, fs::Permissions::from_mode(0o755)).unwrap();
    let launched = launch(&exe, &directory, &setup);
    let (mut connection, instance) = control(launched.address);
    // the server ends the daemon's idle connections
    relay.cut();
    let bound = mount(&mut connection, branch);
    let Reply::Mounted { token, .. } = bound else {
        panic!("{bound:?}");
    };
    let hello = exchange(
        &mut connection,
        3,
        Request::Hello(HelloRequest {
            expected_instance: Some(instance),
            wait_for_store: false,
        }),
    );
    assert!(
        matches!(&hello, Reply::Hello(status) if status.store_session == StoreSession::Open),
        "{hello:?}"
    );
    println!("DOCTOR_STORE_SESSION session=open after_idle_postgresql_disconnect=true");
    let revoked = exchange(&mut connection, 4, Request::RevokeForUnmount(token));
    let Reply::Revoked(_, ticket) = revoked else {
        panic!("{revoked:?}");
    };
    let detached = exchange(&mut connection, 5, Request::DetachRevoked(token, ticket));
    assert!(matches!(detached, Reply::ForceUnmounted(_)), "{detached:?}");
    // the schema goes with the test database, which the runner drops
}
