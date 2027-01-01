//! Independent acceptance tests for LP-542 (Ephemeral-AI-Lab/layerfs-project#542):
//! PostgreSQL Store login/address/`synchronous_commit` changes only while free,
//! closing the three concurrency/lock gaps, long-lived Store reopen on
//! `login_revision`, and retired `dial_revision`/`dials`/`daemon.login` cleanup.
//!
//! Uses only public API and module boundaries whose signatures are unchanged
//! between base (`172098711656c8cc7b945d29178901df0b802291`) and head so every
//! test compiles and executes for base-inversion verification.

#[path = "support/postgres_url.rs"]
mod postgres_url;
#[path = "support/root.rs"]
mod root;

use layerfs_api::Client;
use layerfs_home::disk::{paths, read_record, write_entity, write_record};
use layerfs_home::json::parse;
use layerfs_home::names::{HOST_ENVIRONMENT, HOST_MACHINE};
use layerfs_home::reply::events::Events;
use layerfs_inspect::doctor::probe::{Options, Probe, CHECKS};
use layerfs_inspect::doctor::verdict::{Reason, Status, Verdict};
use layerfs_inspect::doctor::walk::{run_with, Seam};
use layerfs_inspect::node::kind::Id;
use layerfs_inspect::node::{Children, Node};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::lifecycle::host_mount;
use layerfs_sandbox::record::SandboxRecord;
use layerfs_store::admin::open::close;
use layerfs_store::admin::record::store::StoreRecord;
use layerfs_store::backend::postgresql::login;
use postgres::config::Host as PgHost;
use postgres::{Config, NoTls};
use postgres_url::TestDatabase;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

static NEXT_HOME: AtomicU64 = AtomicU64::new(0);

const PW_A_1: &str = "acc542_pw_a_1";
const PW_A_2: &str = "acc542_pw_a_2";
const PW_A_3: &str = "acc542_pw_a_3";
const PW_A_4: &str = "acc542_pw_a_4";
const PW_B_1: &str = "acc542_pw_b_1";

fn t(text: &str) -> SdkValue {
    SdkValue::text(text)
}

fn call_api(
    home: &Path,
    client: Client,
    method: &str,
    mut args: SdkValue,
) -> Result<SdkValue, SdkRefusal> {
    if let SdkValue::Map(entries) = &mut args {
        if !entries.iter().any(|(k, _)| k == "caller") {
            entries.push(("caller".to_owned(), t("accept")));
        }
    }
    let root = Some(root::root_of(home));
    layerfs_api::call_scoped(root, None, method, args, &mut |_| {}, client)
}

/// Deterministic one-shot pause gate for the local PostgreSQL TCP proxy.
struct OneShotPause {
    paused_tx: mpsc::SyncSender<()>,
    resume_rx: Mutex<Option<mpsc::Receiver<()>>>,
}

impl OneShotPause {
    fn trigger_and_wait(&self) {
        let _ = self.paused_tx.send(());
        if let Some(rx) = self.resume_rx.lock().unwrap().take() {
            let _ = rx.recv();
        }
    }
}

struct PauseHandle {
    paused_rx: mpsc::Receiver<()>,
    resume_tx: Option<mpsc::SyncSender<()>>,
}

impl PauseHandle {
    fn wait_until_paused(&self) {
        self.paused_rx
            .recv_timeout(Duration::from_secs(15))
            .expect("proxy gate did not trigger within 15 s");
    }

    fn resume(mut self) {
        if let Some(tx) = self.resume_tx.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for PauseHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.resume_tx.take() {
            let _ = tx.send(());
        }
    }
}

struct AfterAuthGate {
    skip: usize,
    pause: Arc<OneShotPause>,
}

#[derive(Default)]
struct ProxyGates {
    /// Pause the `skip+1`-th server->client stream right before forwarding its
    /// first `ReadyForQuery` (`'Z'`) after PostgreSQL authentication succeeded.
    after_auth: Mutex<Option<AfterAuthGate>>,
    /// Pause the next client->server query read on any active connection.
    next_client_query: Mutex<Option<Arc<OneShotPause>>>,
}

impl ProxyGates {
    fn make_pause() -> (Arc<OneShotPause>, PauseHandle) {
        let (paused_tx, paused_rx) = mpsc::sync_channel(1);
        let (resume_tx, resume_rx) = mpsc::sync_channel(1);
        let pause = Arc::new(OneShotPause {
            paused_tx,
            resume_rx: Mutex::new(Some(resume_rx)),
        });
        let handle = PauseHandle {
            paused_rx,
            resume_tx: Some(resume_tx),
        };
        (pause, handle)
    }

    /// Arm a pause on the `nth` (1-indexed) new connection's `ReadyForQuery`.
    fn arm_after_auth(&self, nth: usize) -> PauseHandle {
        assert!(nth >= 1);
        let (pause, handle) = Self::make_pause();
        *self.after_auth.lock().unwrap() = Some(AfterAuthGate {
            skip: nth - 1,
            pause,
        });
        handle
    }

    fn arm_next_client_query(&self) -> PauseHandle {
        let (pause, handle) = Self::make_pause();
        *self.next_client_query.lock().unwrap() = Some(pause);
        handle
    }

    fn take_after_auth(&self) -> Option<Arc<OneShotPause>> {
        let mut guard = self.after_auth.lock().unwrap();
        let gate = guard.as_mut()?;
        if gate.skip > 0 {
            gate.skip -= 1;
            return None;
        }
        guard.take().map(|gate| gate.pause)
    }

    fn clear_after_auth(&self) {
        let _ = self.after_auth.lock().unwrap().take();
    }

    fn take_next_client_query(&self) -> Option<Arc<OneShotPause>> {
        self.next_client_query.lock().unwrap().take()
    }
}

/// Local TCP proxy forwarding PostgreSQL connections to the test container,
/// allowing exact, sleep-free synchronization at protocol boundaries.
struct PgProxy {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    gates: Arc<ProxyGates>,
    accept_thread: Option<JoinHandle<()>>,
}

impl PgProxy {
    fn start(upstream: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let gates = Arc::new(ProxyGates::default());
        let stop_loop = Arc::clone(&stop);
        let gates_loop = Arc::clone(&gates);

        let accept_thread = std::thread::spawn(move || {
            for incoming in listener.incoming() {
                if stop_loop.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(client) = incoming else {
                    break;
                };
                if stop_loop.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(server) = TcpStream::connect(upstream) else {
                    continue;
                };
                let _ = client.set_nodelay(true);
                let _ = server.set_nodelay(true);
                let (client_r, client_w) = (client.try_clone().unwrap(), client);
                let (server_r, server_w) = (server.try_clone().unwrap(), server);
                let gates_c2s = Arc::clone(&gates_loop);
                let gates_s2c = Arc::clone(&gates_loop);

                std::thread::spawn(move || forward_client_to_server(client_r, server_w, gates_c2s));
                std::thread::spawn(move || forward_server_to_client(server_r, client_w, gates_s2c));
            }
        });

        Self {
            addr,
            stop,
            gates,
            accept_thread: Some(accept_thread),
        }
    }

    fn url_for_db(&self, database: &str) -> String {
        format!(
            "postgresql://127.0.0.1:{}/{database}?sslmode=disable",
            self.addr.port()
        )
    }
}

impl Drop for PgProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.gates.clear_after_auth();
        let _ = self.gates.take_next_client_query();
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
    }
}

fn forward_client_to_server(mut client: TcpStream, mut server: TcpStream, gates: Arc<ProxyGates>) {
    let mut buf = [0u8; 8192];
    while let Ok(n) = client.read(&mut buf) {
        if n == 0 {
            break;
        }
        if let Some(pause) = gates.take_next_client_query() {
            pause.trigger_and_wait();
        }
        if server.write_all(&buf[..n]).is_err() {
            break;
        }
    }
    let _ = server.shutdown(std::net::Shutdown::Both);
}

fn forward_server_to_client(mut server: TcpStream, mut client: TcpStream, gates: Arc<ProxyGates>) {
    let mut saw_first = false;
    let mut saw_ready_for_query = false;
    loop {
        let mut tag = [0u8; 1];
        if server.read_exact(&mut tag).is_err() {
            break;
        }
        // Single-byte SSL response ('N' / 'S') if a client ever probed SSL.
        if !saw_first && matches!(tag[0], b'N' | b'S') {
            saw_first = true;
            if client.write_all(&tag).is_err() {
                break;
            }
            continue;
        }
        saw_first = true;

        let mut len_bytes = [0u8; 4];
        if server.read_exact(&mut len_bytes).is_err() {
            break;
        }
        let len = u32::from_be_bytes(len_bytes) as usize;
        if len < 4 {
            break;
        }
        let mut body = vec![0u8; len - 4];
        if server.read_exact(&mut body).is_err() {
            break;
        }

        if tag[0] == b'Z' && !saw_ready_for_query {
            saw_ready_for_query = true;
            if let Some(pause) = gates.take_after_auth() {
                pause.trigger_and_wait();
            }
        }

        if client.write_all(&tag).is_err()
            || client.write_all(&len_bytes).is_err()
            || client.write_all(&body).is_err()
        {
            break;
        }
    }
    let _ = client.shutdown(std::net::Shutdown::Both);
}

fn upstream_addr(config: &Config) -> SocketAddr {
    let port = config.get_ports().first().copied().unwrap_or(5432);
    let ip: std::net::IpAddr = match (config.get_hosts().first(), config.get_hostaddrs().first()) {
        (_, Some(addr)) => *addr,
        (Some(PgHost::Tcp(host)), None) if host == "localhost" => {
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
        }
        (Some(PgHost::Tcp(host)), None) => host.parse().expect("numeric IP host in PG URL"),
        _ => std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
    };
    SocketAddr::new(ip, port)
}

/// Isolated test fixture: unique home, unique PG database, two dedicated roles,
/// and optional local TCP proxy.
struct Fixture {
    admin: Config,
    database: TestDatabase,
    role_a: String,
    role_b: String,
    scratch: PathBuf,
    home: PathBuf,
    proxy: Option<PgProxy>,
    address: String,
}

impl Fixture {
    fn new(tag: &str, with_proxy: bool) -> Option<Self> {
        let Ok(raw_url) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
            eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
            return None;
        };
        let database = TestDatabase::create(&raw_url, tag);
        let admin = postgres_url::TestPostgres::parse(&raw_url).config;
        let role_a = format!("{}_ra", database.name);
        let role_b = format!("{}_rb", database.name);

        let mut client = admin.connect(NoTls).unwrap();
        for sql in [
            format!("DROP ROLE IF EXISTS {role_a}"),
            format!("DROP ROLE IF EXISTS {role_b}"),
            format!("CREATE ROLE {role_a} SUPERUSER LOGIN PASSWORD '{PW_A_1}'"),
            format!("CREATE ROLE {role_b} SUPERUSER LOGIN PASSWORD '{PW_B_1}'"),
        ] {
            client.batch_execute(&sql).unwrap();
        }

        let seq = NEXT_HOME.fetch_add(1, Ordering::Relaxed);
        let scratch =
            std::env::temp_dir().join(format!("lfs-acc542-{tag}-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scratch);
        let home = scratch.join("home");
        root::made(&home);
        write_record(
            &paths::machine_record(&home, HOST_MACHINE),
            &parse(r#"{"platform":"host"}"#).unwrap(),
        )
        .unwrap();
        write_record(
            &paths::machine_record(&home, "dev"),
            &parse(r#"{"platform":"lima","vm_name":"layerfs-00000000-dev"}"#).unwrap(),
        )
        .unwrap();

        let (proxy, address) = if with_proxy {
            let proxy = PgProxy::start(upstream_addr(&admin));
            let url = proxy.url_for_db(&database.name);
            (Some(proxy), url)
        } else {
            (None, database.pg.address.clone())
        };

        let fixture = Self {
            admin,
            database,
            role_a,
            role_b,
            scratch,
            home,
            proxy,
            address,
        };
        fixture
            .connect_store(&fixture.address, Some(&fixture.role_a), Some(PW_A_1), None)
            .unwrap();
        Some(fixture)
    }

    fn connect_store(
        &self,
        url: &str,
        user: Option<&str>,
        password: Option<&str>,
        sync: Option<&str>,
    ) -> Result<SdkValue, SdkRefusal> {
        let mut args = vec![
            ("store".to_owned(), t("pg")),
            ("url".to_owned(), t(url)),
            ("detail".to_owned(), SdkValue::Bool(true)),
        ];
        if let Some(user) = user {
            args.push(("user".to_owned(), t(user)));
        }
        if let Some(password) = password {
            args.push(("password".to_owned(), t(password)));
        }
        if let Some(sync) = sync {
            args.push(("synchronous_commit".to_owned(), t(sync)));
        }
        call_api(
            &self.home,
            Client::Cli,
            "store.connect",
            SdkValue::Map(args),
        )
    }

    fn disconnect_store(&self) -> Result<SdkValue, SdkRefusal> {
        call_api(
            &self.home,
            Client::Cli,
            "store.disconnect",
            SdkValue::map([("store", t("pg"))]),
        )
    }

    fn alter_role_password(&self, role: &str, password: &str) {
        let mut client = self.admin.connect(NoTls).unwrap();
        client
            .batch_execute(&format!("ALTER ROLE {role} PASSWORD '{password}'"))
            .unwrap();
    }

    fn store_record(&self) -> StoreRecord {
        StoreRecord::read(&self.home, "pg").unwrap().unwrap()
    }

    fn saved_password(&self) -> Option<String> {
        login::read(&self.home, "pg")
            .unwrap()
            .map(|saved| saved.password().to_owned())
    }

    fn write_sandbox_daemon(&self, sandbox: &str, machine: &str, state: &str) {
        let text = format!(
            r#"{{"v":1,"layout":5,"name":"{sandbox}","id":"{sandbox}","machine":"{machine}","daemons":[{{"store":"pg","state":"{state}"}}]}}"#
        );
        write_record(
            &paths::sandbox_record(&self.home, sandbox),
            &parse(&text).unwrap(),
        )
        .unwrap();
    }

    fn remove_sandbox_record(&self, sandbox: &str) {
        let _ = std::fs::remove_dir_all(paths::sandbox_dir(&self.home, sandbox));
    }

    fn alt_address(&self) -> String {
        if self.address.contains('?') {
            format!("{}&application_name=accept_alt", self.address)
        } else {
            format!("{}?application_name=accept_alt", self.address)
        }
    }

    fn sessions_of(&self, role: &str) -> Vec<i32> {
        let mut client = self.admin.connect(NoTls).unwrap();
        let rows = client
            .query(
                "SELECT pid FROM pg_stat_activity WHERE usename = $1 ORDER BY pid",
                &[&role],
            )
            .unwrap();
        rows.iter().map(|row| row.get(0)).collect()
    }

    fn init_project(&self, name: &str) {
        let source = self.scratch.join(format!("src-{name}"));
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("hello.txt"), "hello\n").unwrap();
        call_api(
            &self.home,
            Client::Cli,
            "project.init",
            SdkValue::map([
                ("project", t(&format!("pg/{name}"))),
                ("folder", t(source.to_str().unwrap())),
            ]),
        )
        .unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Ok(Some(record)) = StoreRecord::read(&self.home, "pg") {
            let _ = close::close(&record.postgresql_key(&self.home, "pg"));
        }
        // Drop proxy after closing our own Store connections.
        self.proxy.take();
        if let Ok(mut client) = self.admin.connect(NoTls) {
            let _ = client.batch_execute(&format!(
                "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                self.database.name
            ));
            let _ = client.batch_execute(&format!("DROP ROLE IF EXISTS {}", self.role_a));
            let _ = client.batch_execute(&format!("DROP ROLE IF EXISTS {}", self.role_b));
        }
        let _ = std::fs::remove_dir_all(&self.scratch);
    }
}

fn assert_connect_in_use(refusal: &SdkRefusal, holder_fragment: &str) {
    assert_eq!(refusal.code, "InUse", "{refusal:?}");
    let msg = &refusal.message;
    for expected in [
        holder_fragment,
        "change only while nothing uses it",
        "set the old one back first",
        "commit the changes",
        "layerfs sandbox remove <sandbox>",
        "--force` loses uncommitted changes",
    ] {
        assert!(
            msg.contains(expected),
            "missing `{expected}` in refusal: {msg}"
        );
    }
    for secret in [PW_A_1, PW_A_2, PW_A_3, PW_A_4, PW_B_1] {
        assert!(
            !msg.contains(secret),
            "secret `{secret}` leaked in refusal: {msg}"
        );
    }
}

/// Gap 1 (same-process window + panic unwind):
/// While a host mount wrote its `host` daemon entry and holds
/// `machine/<host>/mount.lock` without holding `sandbox/.host.lock` yet,
/// both `store connect` (changing login or `synchronous_commit`) and
/// `store disconnect` refuse `InUse`. Once the RAII guard drops on panic
/// unwind, both changes and disconnect succeed.
#[test]
fn accept_lp542_gap1_host_mount_window_refuses_connect_and_disconnect() {
    let Some(fixture) = Fixture::new("g1_win", false) else {
        return;
    };

    // Enter exact Gap 1 window: home lock taken -> mount.lock acquired ->
    // host daemon entry written -> home lock released; NO sandbox/.host.lock
    // held and NO daemon record written.
    let mount_guard = {
        let _home_lock = layerfs_home::lock::home::take(&fixture.home).unwrap();
        let guard = host_mount::begin(&fixture.home).unwrap();
        fixture.write_sandbox_daemon(HOST_ENVIRONMENT, HOST_MACHINE, "starting");
        guard
    };

    let login_refusal = fixture
        .connect_store(&fixture.address, Some(&fixture.role_b), Some(PW_B_1), None)
        .unwrap_err();
    assert_connect_in_use(&login_refusal, "running Sandboxes: host");

    let sync_refusal = fixture
        .connect_store(&fixture.address, None, None, Some("on"))
        .unwrap_err();
    assert_connect_in_use(&sync_refusal, "running Sandboxes: host");

    let disc_refusal = fixture.disconnect_store().unwrap_err();
    assert_eq!(disc_refusal.code, "InUse", "{disc_refusal:?}");
    assert!(
        disc_refusal.message.contains("host"),
        "expected host holder in disconnect refusal: {disc_refusal:?}"
    );

    // The host daemon entry must NOT have been wiped by forget_gone.
    let host_rec = SandboxRecord::read(&fixture.home, HOST_ENVIRONMENT)
        .unwrap()
        .unwrap();
    assert!(
        host_rec.daemon_of("pg").is_some(),
        "host daemon entry must stay during mount window"
    );

    // Unwinding a panic drops HostMount and releases machine/<host>/mount.lock.
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _guard = mount_guard;
        panic!("simulated host mount failure");
    }));
    assert!(unwound.is_err());

    // After release, login change and disconnect both succeed.
    fixture
        .connect_store(&fixture.address, Some(&fixture.role_b), Some(PW_B_1), None)
        .unwrap();
    assert_eq!(
        fixture.store_record().text("user"),
        Some(fixture.role_b.as_str())
    );
    fixture.disconnect_store().unwrap();
}

/// Ignored helper spawned by `accept_lp542_gap1_host_mount_window_child_exit_releases_lock`.
#[test]
#[ignore = "spawned helper for cross-process Gap 1 acceptance test"]
fn accept_lp542_gap1_child_holder() {
    let Some(home) = std::env::var_os("LAYERFS_ACC542_HOME") else {
        return;
    };
    let Some(ready) = std::env::var_os("LAYERFS_ACC542_READY") else {
        return;
    };
    let home = PathBuf::from(home);
    let _mount = {
        let _home_lock = layerfs_home::lock::home::take(&home).unwrap();
        let mount = host_mount::begin(&home).unwrap();
        let text = format!(
            r#"{{"v":1,"layout":5,"name":"{HOST_ENVIRONMENT}","id":"{HOST_ENVIRONMENT}","machine":"{HOST_MACHINE}","daemons":[{{"store":"pg","state":"starting"}}]}}"#
        );
        write_record(
            &paths::sandbox_record(&home, HOST_ENVIRONMENT),
            &parse(&text).unwrap(),
        )
        .unwrap();
        mount
    };
    std::fs::write(ready, b"ready").unwrap();
    // Hold lock until parent sends SIGKILL (blocks on stdin EOF without sleeping).
    let mut byte = [0u8; 1];
    let _ = std::io::stdin().read(&mut byte);
}

/// Gap 1 (cross-process crash/SIGKILL recovery):
/// When another process holds `machine/<host>/mount.lock` in the host mount
/// window, both `store connect` and `store disconnect` refuse `InUse`.
/// When that process crashes (`SIGKILL`), the OS releases the lock and both
/// `store connect` and `store disconnect` immediately recover.
#[test]
fn accept_lp542_gap1_host_mount_window_child_exit_releases_lock() {
    let Some(fixture) = Fixture::new("g1_proc", false) else {
        return;
    };
    let ready = fixture.scratch.join("child_ready");
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "accept_lp542_gap1_child_holder",
            "--ignored",
            "--nocapture",
        ])
        .env("LAYERFS_ACC542_HOME", &fixture.home)
        .env("LAYERFS_ACC542_READY", &ready)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(15);
    layerfs_os::process::wait_while(deadline, Duration::from_millis(5), || !ready.exists());
    assert!(ready.exists(), "child holder did not enter Gap 1 window");

    let connect_err = fixture
        .connect_store(&fixture.address, Some(&fixture.role_b), Some(PW_B_1), None)
        .unwrap_err();
    assert_connect_in_use(&connect_err, "running Sandboxes: host");

    let disc_err = fixture.disconnect_store().unwrap_err();
    assert_eq!(disc_err.code, "InUse", "{disc_err:?}");
    assert!(disc_err.message.contains("host"), "{disc_err:?}");

    // Kill the holder process abruptly and wait for OS cleanup.
    let pid = nix::unistd::Pid::from_raw(i32::try_from(child.id()).unwrap());
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL).unwrap();
    let _ = child.wait();

    fixture
        .connect_store(&fixture.address, Some(&fixture.role_b), Some(PW_B_1), None)
        .unwrap();
    assert_eq!(
        fixture.store_record().text("user"),
        Some(fixture.role_b.as_str())
    );
    fixture.disconnect_store().unwrap();
}

/// Gap 2 (no saved password deadlock exception & all three rejection boundaries):
/// While a Sandbox occupies the Store and the home has no saved password:
/// - changing `synchronous_commit`, changing `url`, or changing `user` alongside
///   supplying the password MUST still refuse `InUse` with safe switch steps
///   and `--force` warning (leaving password unsaved);
/// - supplying the password with identical `url`, `user`, and `synchronous_commit`
///   (both explicit same value and omitted) MUST succeed;
/// - once saved, subsequent password changes while still occupied MUST refuse `InUse`.
#[test]
fn accept_lp542_gap2_no_saved_password_allows_fill_in_but_refuses_any_other_change() {
    let Some(fixture) = Fixture::new("g2_fill", false) else {
        return;
    };
    fixture.write_sandbox_daemon("sb_busy", "dev", "started");
    login::forget(&fixture.home, "pg").unwrap();
    assert_eq!(fixture.saved_password(), None);

    // 1. Changing synchronous_commit while filling in password -> InUse
    let sync_err = fixture
        .connect_store(
            &fixture.address,
            Some(&fixture.role_a),
            Some(PW_A_1),
            Some("on"),
        )
        .unwrap_err();
    assert_connect_in_use(&sync_err, "running Sandboxes: sb_busy");
    assert_eq!(fixture.saved_password(), None);
    assert_eq!(
        fixture.store_record().text("synchronous_commit"),
        Some("local")
    );

    // 2. Changing address while filling in password -> InUse
    let alt_url = fixture.alt_address();
    let url_err = fixture
        .connect_store(&alt_url, Some(&fixture.role_a), Some(PW_A_1), None)
        .unwrap_err();
    assert_connect_in_use(&url_err, "running Sandboxes: sb_busy");
    assert_eq!(fixture.saved_password(), None);
    assert_eq!(
        fixture.store_record().text("url"),
        Some(fixture.address.as_str())
    );

    // 3. Changing user while filling in password -> InUse
    let user_err = fixture
        .connect_store(&fixture.address, Some(&fixture.role_b), Some(PW_B_1), None)
        .unwrap_err();
    assert_connect_in_use(&user_err, "running Sandboxes: sb_busy");
    assert_eq!(fixture.saved_password(), None);
    assert_eq!(
        fixture.store_record().text("user"),
        Some(fixture.role_a.as_str())
    );

    // 4. Same url + same user + explicit same synchronous_commit -> allowed
    let filled = fixture
        .connect_store(
            &fixture.address,
            Some(&fixture.role_a),
            Some(PW_A_1),
            Some("local"),
        )
        .unwrap();
    assert_eq!(filled.get_text("outcome"), Some("updated"));
    assert_eq!(fixture.saved_password().as_deref(), Some(PW_A_1));

    // 5. Same url + same user + omitted synchronous_commit -> also allowed
    login::forget(&fixture.home, "pg").unwrap();
    let filled_omitted = fixture
        .connect_store(&fixture.address, Some(&fixture.role_a), Some(PW_A_1), None)
        .unwrap();
    assert_eq!(filled_omitted.get_text("outcome"), Some("updated"));
    assert_eq!(fixture.saved_password().as_deref(), Some(PW_A_1));

    // 6. Once saved, changing to a new password while sb_busy still holds Store -> InUse
    fixture.alter_role_password(&fixture.role_a, PW_A_2);
    let rotate_err = fixture
        .connect_store(&fixture.address, Some(&fixture.role_a), Some(PW_A_2), None)
        .unwrap_err();
    assert_connect_in_use(&rotate_err, "running Sandboxes: sb_busy");
    assert_eq!(fixture.saved_password().as_deref(), Some(PW_A_1));
}

/// Gap 3 (concurrent `store connect` re-checks saved password under lock):
/// Without `dial_revision`, if another `store connect` updates the saved
/// password after Connect A completed its pre-check (outside locks), Connect A
/// MUST fail with `Conflict` under the locks and NEVER silently overwrite what
/// Connect B saved. Verified for both password-vs-password and
/// setting-only-vs-password races through the public `store.connect` API.
#[test]
fn accept_lp542_gap3_concurrent_connect_rechecks_password_under_lock() {
    let Some(fixture) = Fixture::new("g3_race", true) else {
        return;
    };
    let proxy = fixture.proxy.as_ref().unwrap();

    // --- Subcase A: pure password-vs-password race (url/user/sync identical) ---
    // `check::same_store` opens 2 PG connections (`access`, then `read_binding`);
    // pause on the 2nd connection's ReadyForQuery so both auth checks succeed
    // with PW_A_2 before Connect B rotates the PG role to PW_A_3.
    fixture.alter_role_password(&fixture.role_a, PW_A_2);
    let pause_a = proxy.gates.arm_after_auth(2);

    let home_a = fixture.home.clone();
    let addr_a = fixture.address.clone();
    let role_a = fixture.role_a.clone();
    let thread_a = std::thread::spawn(move || {
        call_api(
            &home_a,
            Client::Cli,
            "store.connect",
            SdkValue::map([
                ("store", t("pg")),
                ("url", t(&addr_a)),
                ("user", t(&role_a)),
                ("password", t(PW_A_2)),
            ]),
        )
    });

    // Thread A has already read PW_A_1 from disk and authenticated with PW_A_2.
    pause_a.wait_until_paused();

    // Connect B rotates password to PW_A_3 and saves it while Thread A is paused.
    fixture.alter_role_password(&fixture.role_a, PW_A_3);
    fixture
        .connect_store(&fixture.address, Some(&fixture.role_a), Some(PW_A_3), None)
        .unwrap();
    let rev_b = fixture.store_record().login_revision().map(str::to_owned);
    assert_eq!(fixture.saved_password().as_deref(), Some(PW_A_3));

    // Resume Thread A so it finishes pre-check and enters lock-guarded save.
    pause_a.resume();
    let err_a = thread_a
        .join()
        .unwrap()
        .expect_err("stale concurrent connect must be rejected as Conflict");
    assert_eq!(err_a.code, "Conflict", "{err_a:?}");
    assert_eq!(
        fixture.saved_password().as_deref(),
        Some(PW_A_3),
        "Connect B's password must not be silently overwritten"
    );
    assert_eq!(fixture.store_record().login_revision(), rev_b.as_deref());
    assert_eq!(
        fixture.store_record().text("dial_revision"),
        None,
        "dial_revision must no longer be written"
    );

    // --- Subcase B: setting-only connect vs concurrent password update ---
    let pause_b = proxy.gates.arm_after_auth(2);
    let home_b = fixture.home.clone();
    let addr_b = fixture.address.clone();
    let thread_b = std::thread::spawn(move || {
        call_api(
            &home_b,
            Client::Cli,
            "store.connect",
            SdkValue::map([
                ("store", t("pg")),
                ("url", t(&addr_b)),
                ("synchronous_commit", t("on")),
            ]),
        )
    });

    pause_b.wait_until_paused();

    fixture.alter_role_password(&fixture.role_a, PW_A_4);
    fixture
        .connect_store(&fixture.address, Some(&fixture.role_a), Some(PW_A_4), None)
        .unwrap();

    pause_b.resume();
    let err_b = thread_b
        .join()
        .unwrap()
        .expect_err("setting-only connect after password update must be Conflict");
    assert_eq!(err_b.code, "Conflict", "{err_b:?}");
    assert_eq!(fixture.saved_password().as_deref(), Some(PW_A_4));
    assert_eq!(
        fixture.store_record().text("synchronous_commit"),
        Some("local")
    );
}

/// Step 1 (long-lived process re-checks `login_revision` before reusing cached Store):
/// - While a call is actively running on the cached Store opened at `rev1`, a
///   call that observes `rev2` MUST be refused `InUse`;
/// - Once the in-flight call finishes (entry idle), the next call observing
///   `rev2` MUST close the old Store sessions (`role_a`) and reopen at the new
///   login (`role_b`).
#[test]
fn accept_lp542_step1_long_lived_reopens_on_login_revision_and_refuses_in_flight() {
    let Some(fixture) = Fixture::new("s1_reopen", true) else {
        return;
    };
    fixture.init_project("app");

    // 1. First long-lived call (Client::Rust disables one-shot) opens and caches
    //    Store `pg` at login_revision rev1 using role_a.
    call_api(
        &fixture.home,
        Client::Rust,
        "branch.list",
        SdkValue::map([("project", t("pg/app"))]),
    )
    .unwrap();
    let before_a = fixture.sessions_of(&fixture.role_a);
    assert!(
        !before_a.is_empty(),
        "long-lived client should hold open PG session(s) for role_a"
    );
    assert!(fixture.sessions_of(&fixture.role_b).is_empty());

    // 2. Arm proxy to pause the next query on the already-open cached connection
    //    so Thread 1 stays inside `cache::call` with `entry.calls == 1`.
    let proxy = fixture.proxy.as_ref().unwrap();
    let pause_query = proxy.gates.arm_next_client_query();

    let home_inflight = fixture.home.clone();
    let inflight = std::thread::spawn(move || {
        call_api(
            &home_inflight,
            Client::Rust,
            "branch.list",
            SdkValue::map([("project", t("pg/app"))]),
        )
    });

    pause_query.wait_until_paused();

    // 3. Simulate another process updating the Store login to role_b with a new
    //    login_revision while Thread 1 is in-flight on rev1.
    login::save(&fixture.home, "pg", PW_B_1).unwrap();
    let updated = fixture
        .store_record()
        .with("user", t(&fixture.role_b))
        .with_new_login_revision()
        .unwrap();
    updated.write(&fixture.home).unwrap();

    // 4. A call observing the new login_revision while rev1 has a call in-flight
    //    MUST be refused InUse immediately (without waiting on the cached PG
    //    connection). Run it on a helper thread with a bounded wait so a broken
    //    implementation that ignores login_revision and queues behind Thread 1
    //    fails cleanly instead of deadlocking.
    let (busy_tx, busy_rx) = mpsc::sync_channel(1);
    let home_busy = fixture.home.clone();
    let busy_thread = std::thread::spawn(move || {
        let res = call_api(
            &home_busy,
            Client::Rust,
            "branch.list",
            SdkValue::map([("project", t("pg/app"))]),
        );
        let _ = busy_tx.send(res);
    });

    let busy_result = busy_rx.recv_timeout(Duration::from_secs(2));
    // 5. Let Thread 1 finish so `entry.calls` returns to 0 (and unblock
    //    busy_thread if a broken build queued it behind Thread 1).
    pause_query.resume();
    inflight.join().unwrap().unwrap();
    let _ = busy_thread.join();

    let busy_err = busy_result
        .expect("call observing new login_revision must fail InUse promptly while old call is in-flight")
        .expect_err("call observing new login_revision must be refused InUse while old call is in-flight");
    assert_eq!(busy_err.code, "InUse", "{busy_err:?}");

    // 6. Now idle, the next call observing rev2 closes role_a sessions and
    //    reopens the Store with role_b.
    call_api(
        &fixture.home,
        Client::Rust,
        "branch.list",
        SdkValue::map([("project", t("pg/app"))]),
    )
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut after_a = fixture.sessions_of(&fixture.role_a);
    layerfs_os::process::wait_while(deadline, Duration::from_millis(20), || {
        after_a = fixture.sessions_of(&fixture.role_a);
        !after_a.is_empty()
    });
    assert!(
        after_a.is_empty(),
        "old role_a sessions must be closed after reopen: {after_a:?}"
    );
    let after_b = fixture.sessions_of(&fixture.role_b);
    assert!(
        !after_b.is_empty(),
        "reopened Store must hold active PG session(s) for role_b"
    );
}

/// Core occupancy table:
/// - Changing only `synchronous_commit` while held by a Sandbox OR by another
///   live process's lease refuses `InUse`;
/// - Repeating `store connect` with identical values (omitted or explicit)
///   ALWAYS succeeds while held and NEVER changes `login_revision`;
/// - Once all holders are gone, `synchronous_commit`-only change succeeds and
///   bumps `login_revision`.
#[test]
fn accept_lp542_occupancy_synchronous_commit_and_idempotent_same_values() {
    let Some(fixture) = Fixture::new("occ_core", false) else {
        return;
    };
    let rev0 = fixture
        .store_record()
        .login_revision()
        .expect("initial login_revision")
        .to_owned();

    // --- Held by a recorded Sandbox on a remote/non-answering machine ---
    fixture.write_sandbox_daemon("sb_remote", "dev", "started");

    // Same values (omitted and explicit) -> always allowed, login_revision unchanged
    for (user, pw, sync) in [
        (None, None, None),
        (Some(fixture.role_a.as_str()), Some(PW_A_1), Some("local")),
    ] {
        let answer = fixture
            .connect_store(&fixture.address, user, pw, sync)
            .unwrap();
        assert_eq!(answer.get_text("outcome"), Some("updated"));
        assert_eq!(
            fixture.store_record().login_revision(),
            Some(rev0.as_str()),
            "idempotent same-value connect must not bump login_revision"
        );
    }

    // synchronous_commit-only change while held by Sandbox -> InUse
    let sb_sync_err = fixture
        .connect_store(&fixture.address, None, None, Some("on"))
        .unwrap_err();
    assert_connect_in_use(&sb_sync_err, "running Sandboxes: sb_remote");
    assert_eq!(
        fixture.store_record().text("synchronous_commit"),
        Some("local")
    );
    assert_eq!(fixture.store_record().login_revision(), Some(rev0.as_str()));

    fixture.remove_sandbox_record("sb_remote");

    // --- Held by another live process's Store lease ---
    let mut sleeper = std::process::Command::new("/bin/sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let leases = paths::lease_dir(&fixture.home, "pg");
    std::fs::create_dir_all(&leases).unwrap();
    std::fs::write(
        leases.join(sleeper.id().to_string()),
        sleeper.id().to_string(),
    )
    .unwrap();

    // Same-value connect still allowed while another process holds a lease
    fixture
        .connect_store(&fixture.address, None, None, None)
        .unwrap();
    assert_eq!(fixture.store_record().login_revision(), Some(rev0.as_str()));

    // synchronous_commit-only change refused InUse naming the process pid
    let lease_sync_err = fixture
        .connect_store(&fixture.address, None, None, Some("on"))
        .unwrap_err();
    let pid_text = format!("open in process {}", sleeper.id());
    let _ = sleeper.kill();
    let _ = sleeper.wait();
    assert_connect_in_use(&lease_sync_err, &pid_text);
    assert_eq!(
        fixture.store_record().text("synchronous_commit"),
        Some("local")
    );

    // --- Free Store: synchronous_commit change succeeds & bumps login_revision ---
    fixture
        .connect_store(&fixture.address, None, None, Some("on"))
        .unwrap();
    assert_eq!(
        fixture.store_record().text("synchronous_commit"),
        Some("on")
    );
    assert_ne!(
        fixture.store_record().login_revision(),
        Some(rev0.as_str()),
        "saved setting change must bump login_revision"
    );
}

/// Minimal `Seam` for running doctor walk over synthetic sandbox + daemon nodes.
#[derive(Default)]
struct DoctorSeam {
    nodes: HashMap<Id, Node>,
    children: HashMap<Id, Vec<Id>>,
    remote: HashMap<Id, Result<Vec<(Node, Verdict)>, Reason>>,
}

impl DoctorSeam {
    fn add(&mut self, parent: Option<&str>, text: &str) {
        let id = Id::parse(text).unwrap();
        let node = Node {
            id: id.clone(),
            fields: Vec::new(),
            depends: Vec::new(),
        };
        if let Some(parent) = parent {
            self.children
                .entry(Id::parse(parent).unwrap())
                .or_default()
                .push(id.clone());
        }
        self.nodes.insert(id, node);
    }
}

impl Seam for DoctorSeam {
    fn locate(&self, _: &Path, id: &Id) -> Result<Node, SdkRefusal> {
        self.nodes.get(id).cloned().ok_or_else(|| SdkRefusal {
            code: "NotFound".to_owned(),
            message: format!("{id} missing"),
            detail: SdkValue::Null,
        })
    }

    fn children(&self, _: &Path, node: &Node) -> Children {
        let nodes = self
            .children
            .get(&node.id)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|id| self.nodes[&id].clone())
            .collect();
        Children {
            nodes,
            not_listed: Vec::new(),
        }
    }

    fn probe(&self, _: &Probe<'_>) -> Verdict {
        Verdict::ok()
    }

    fn remote(&self, probe: &Probe<'_>) -> Option<Result<Vec<(Node, Verdict)>, Reason>> {
        self.remote.get(&probe.node.id).cloned()
    }
}

fn find_walked<'a>(
    node: &'a layerfs_inspect::doctor::walk::Walked,
    want: &str,
) -> &'a layerfs_inspect::doctor::walk::Walked {
    if node.node.id.to_string() == want {
        return node;
    }
    for child in &node.children {
        if child.node.id.to_string() == want {
            return child;
        }
    }
    panic!("walked node {want} not found in {node:?}");
}

/// Legacy compatibility + doctor cleanup:
/// - `CHECKS` must NOT list retired `daemon.login`;
/// - Historical Store records carrying `dial_revision` and Sandbox daemon
///   entries carrying `dials` must read silently without error, survive
///   `store connect` updates, and produce `(Status::Ok, None)` in doctor
///   (both local probe and remote worker answer), never `daemon.login`.
#[test]
fn accept_lp542_legacy_dial_fields_silent_compat_and_no_doctor_daemon_login() {
    let Some(fixture) = Fixture::new("legacy_doc", false) else {
        return;
    };

    // 1. Doctor check catalogue must not contain `daemon.login`.
    assert!(
        !CHECKS.iter().any(|c| c.code == "daemon.login"),
        "retired check `daemon.login` must not remain in CHECKS"
    );

    // 2. Inject retired `dial_revision` into Store record and retired `dials`
    //    (mismatched!) into Sandbox daemon entry.
    let store_with_legacy = fixture
        .store_record()
        .with("dial_revision", t("legacy-rev-2"));
    store_with_legacy.write(&fixture.home).unwrap();

    let sandbox_json = SdkValue::map([
        ("v", SdkValue::Int(1)),
        ("layout", SdkValue::Int(5)),
        ("name", t("sb_legacy")),
        ("id", t("sb_legacy")),
        ("machine", t("dev")),
        (
            "daemons",
            SdkValue::List(vec![SdkValue::map([
                ("store", t("pg")),
                ("state", t("started")),
                ("workspaces", SdkValue::Int(4)),
                ("dials", t("legacy-rev-1")),
            ])]),
        ),
    ]);
    write_entity(
        &paths::sandbox_record(&fixture.home, "sb_legacy"),
        &sandbox_json,
    )
    .unwrap();

    // 3. Both records read silently without error and keep unknown fields.
    assert_eq!(
        fixture.store_record().text("dial_revision"),
        Some("legacy-rev-2")
    );
    let sb_rec = SandboxRecord::read(&fixture.home, "sb_legacy")
        .unwrap()
        .unwrap();
    assert_eq!(sb_rec.daemon_of("pg").unwrap().workspaces(), Some(4));
    let raw_sb = read_record(&paths::sandbox_record(&fixture.home, "sb_legacy"))
        .unwrap()
        .unwrap();
    assert!(format!("{raw_sb:?}").contains("legacy-rev-1"));

    // 4. Doctor walk over daemon:sb_legacy/pg must be Ok (no `daemon.login`
    //    warning) for both local and remote-worker paths.
    for remote in [false, true] {
        let mut seam = DoctorSeam::default();
        seam.add(None, "sandbox:sb_legacy");
        seam.add(Some("sandbox:sb_legacy"), "daemon:sb_legacy/pg");
        if remote {
            let sb_node = seam.nodes[&Id::parse("sandbox:sb_legacy").unwrap()].clone();
            let dm_node = seam.nodes[&Id::parse("daemon:sb_legacy/pg").unwrap()].clone();
            seam.remote.insert(
                sb_node.id.clone(),
                Ok(vec![(sb_node, Verdict::ok()), (dm_node, Verdict::ok())]),
            );
        }
        let mut sink = |_| {};
        let mut events = Events::new(&mut sink);
        let options = Options {
            full: true,
            ..Options::default()
        };
        let report = run_with(
            &seam,
            &fixture.home,
            &Id::parse("sandbox:sb_legacy").unwrap(),
            &options,
            &mut events,
        )
        .unwrap();
        let dm = find_walked(&report.root, "daemon:sb_legacy/pg");
        assert_eq!(
            (dm.verdict.status, dm.verdict.check),
            (Status::Ok, None),
            "remote={remote}: retired dial_revision/dials must not trigger daemon.login"
        );
    }

    // 5. Same-value connect works while sb_legacy exists; once sb_legacy is
    //    removed, changing synchronous_commit works and leaves retired field intact.
    fixture
        .connect_store(&fixture.address, None, None, None)
        .unwrap();
    fixture.remove_sandbox_record("sb_legacy");
    fixture
        .connect_store(&fixture.address, None, None, Some("on"))
        .unwrap();
    assert_eq!(
        fixture.store_record().text("synchronous_commit"),
        Some("on")
    );
    assert_eq!(
        fixture.store_record().text("dial_revision"),
        Some("legacy-rev-2"),
        "retired dial_revision must remain untouched"
    );
}
