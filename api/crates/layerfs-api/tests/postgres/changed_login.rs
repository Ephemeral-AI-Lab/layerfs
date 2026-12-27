//! A placement that replaces a running daemon after `store connect` changed
//! what its Store dials (Ephemeral-AI-Lab/layerfs#1277), with real daemons in
//! this host's environment: the earlier daemon's process ends and one that
//! dials the new login starts. While the new address is not reached, the
//! earlier daemon and what it holds stay, `force` or not, and a server that
//! takes the login and then says nothing holds the mount for a bounded time.
//! A process that knew an earlier daemon of the Store uses the one another
//! process started since, and does not end it.
//! The calls themselves (`workspace.mount --host`, `sandbox.doctor`) are run
//! too, on a Branch that is not there: the daemon is placed and refuses.
//!
//! Needs `LAYERFS_TEST_POSTGRES_URL` with CREATEDB and CREATEROLE, a non-root
//! identity and the built daemon. Nothing is mounted, so no FUSE is needed.
use crate::postgres_url::TestDatabase;
use layerfs_api::Client;
use layerfs_home::names::HOST_MACHINE;
use layerfs_os::process::LocalProcess;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::record::{discovery, WorkspaceRecord};
use layerfs_sandbox::route::machine::{send, Deploy, Host, Message};
use layerfs_sandbox::route::place;
use layerfs_store::admin::record::store::StoreRecord;
use postgres::NoTls;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn t(text: &str) -> SdkValue {
    SdkValue::text(text)
}

pub(crate) fn answer(home: &Path, method: &str, args: SdkValue) -> Result<SdkValue, SdkRefusal> {
    let root = Some(crate::root::root_of(home));
    let call = layerfs_api::call_scoped;
    call(root, None, method, args, &mut |_| {}, Client::Cli)
}

fn cli(home: &Path, method: &str, args: SdkValue) -> SdkValue {
    answer(home, method, args).unwrap()
}

/// Role `name`, dropped at the end.
pub(crate) struct Role(pub(crate) postgres::Config, pub(crate) String);

impl Drop for Role {
    fn drop(&mut self) {
        if let Ok(mut admin) = self.0.connect(NoTls) {
            let _ = admin.batch_execute(&format!("DROP ROLE IF EXISTS {}", self.1));
        }
    }
}

/// The password of the second login.
pub(crate) const SECRET: &str = "only-this-test-s";

/// Store `shop` with project `shop/api`, connected with the server's own
/// login; `role` is another one.
pub(crate) struct Fixture {
    scratch: PathBuf,
    pub(crate) home: PathBuf,
    pub(crate) folder: PathBuf,
    deploy: Deploy,
    pub(crate) role: Role,
    database: TestDatabase,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let host = self.host();
        let _ = layerfs_sandbox::lifecycle::serve::reclaim_daemon(&host, "shop");
        let _ = std::fs::remove_dir_all(&self.scratch);
        layerfs_api::close();
    }
}

impl Fixture {
    /// `None` where no server is given or the daemon cannot run.
    pub(crate) fn new(tag: &str) -> Option<Self> {
        Self::connected(tag, None)
    }
    fn connected(tag: &str, blob_config: Option<&str>) -> Option<Self> {
        let Ok(url) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
            eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
            return None;
        };
        if nix::unistd::geteuid().is_root() || nix::unistd::getegid().as_raw() == 0 {
            eprintln!("NOT_RUN: the process Sandbox requires a non-root command identity");
            return None;
        }
        let database = TestDatabase::create(&url, tag);
        let role = Role(url.parse().unwrap(), format!("{}_b", database.name));
        let create = format!("CREATE ROLE {} SUPERUSER LOGIN PASSWORD '{SECRET}'", role.1);
        let mut admin = role.0.connect(NoTls).unwrap();
        admin.batch_execute(&create).unwrap();

        let scratch = std::env::temp_dir().join(format!("lfs-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scratch);
        let (home, source) = (scratch.join("home"), scratch.join("source"));
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("a.txt"), "a\n").unwrap();
        crate::root::made(&home);
        let runs = scratch.join("runs");
        std::fs::create_dir(&runs).unwrap();
        let fixture = Self {
            deploy: deploy(&runs),
            folder: home.join("sandbox").join("host"),
            scratch,
            home,
            role,
            database,
        };
        if let Some(config) = blob_config {
            let pg = &fixture.database.pg;
            cli(
                &fixture.home,
                "store.connect",
                SdkValue::map([
                    ("store", t("shop")),
                    ("url", t(&pg.address)),
                    ("user", t(&pg.user)),
                    ("password", t(&pg.password)),
                    ("blob_store", t("minio://layerfs-packs/sandbox")),
                    ("blob_config", t(config)),
                ]),
            );
        } else {
            fixture.first_login();
        }
        let folder = ("folder", t(source.to_str().unwrap()));
        let init = SdkValue::map([("project", t("shop/api")), folder]);
        cli(&fixture.home, "project.init", init);
        Some(fixture)
    }

    fn connect(&self, user: &str, password: &str) {
        let args = [
            ("store", t("shop")),
            ("url", t(&self.database.pg.address)),
            ("user", t(user)),
            ("password", t(password)),
        ];
        cli(&self.home, "store.connect", SdkValue::map(args));
    }

    pub(crate) fn first_login(&self) {
        self.connect(&self.database.pg.user, &self.database.pg.password);
    }

    pub(crate) fn second_login(&self) {
        self.connect(&self.role.1, SECRET);
    }

    /// The host environment, running.
    pub(crate) fn environment(&self) {
        layerfs_home::disk::private_dir(&self.folder).unwrap();
        let platform = match cfg!(target_os = "linux") {
            true => "linux",
            false => "mac",
        };
        let start = layerfs_sandbox::lifecycle::boot::start;
        drop(start((&self.host(), platform, None), &self.folder).unwrap());
    }

    /// The daemon the home's records name.
    pub(crate) fn daemon(&self) -> LocalProcess {
        let record = discovery::daemon_record(&self.folder, "shop").unwrap();
        let pid = u32::try_from(record.unwrap().pid().unwrap()).unwrap();
        LocalProcess::observe(pid).unwrap()
    }

    /// A mount of Store `shop` as its record and saved login are now.
    pub(crate) fn host(&self) -> Host {
        host(&self.home, &self.deploy)
    }

    /// [`another_process`] mounts, with Workspace `w` when `holds`, after it
    /// connected the Store with the second login when `connects`.
    fn elsewhere(&self, connects: bool, holds: bool) {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        let test = "changed_login::another_process";
        child.args(["--exact", test, "--ignored", "--nocapture"]);
        child.env("LAYERFS_TEST_LOGIN_HOME", &self.home);
        child.env("LAYERFS_TEST_LOGIN_RUNS", self.scratch.join("runs"));
        if connects {
            child.env("LAYERFS_TEST_LOGIN_ADDRESS", &self.database.pg.address);
            child.env("LAYERFS_TEST_LOGIN_USER", &self.role.1);
        }
        if holds {
            child.env("LAYERFS_TEST_LOGIN_HOLDS", "1");
        }
        let output = child.output().unwrap();
        let said = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && said.contains("placed"), "{said}");
    }

    /// The sessions of the second login on the server.
    fn sessions(&self) -> i64 {
        let sql = "SELECT count(*) FROM pg_stat_activity WHERE usename = $1";
        let mut admin = self.role.0.connect(NoTls).unwrap();
        admin.query_one(sql, &[&self.role.1]).unwrap().get(0)
    }

    /// Whether a mount as `host` started a daemon, and the one it is on.
    pub(crate) fn place(
        &self,
        host: &Host,
        force: bool,
    ) -> Result<(bool, LocalProcess), SdkRefusal> {
        let (_, started) = place::place(host, 4, force)?;
        Ok((started, self.daemon()))
    }

    fn record_workspace(&self) -> PathBuf {
        record_workspace(&self.folder)
    }

    /// The build the calls start this Store's daemon from, and the Store
    /// attached to this host. The caller holds the environment's turn.
    pub(crate) fn callable(&self) {
        let build = self.scratch.join("build");
        let bin = match cfg!(target_os = "linux") {
            true => (build.join("bundle")).join(format!("linux-{}", std::env::consts::ARCH)),
            false => build.join("bin"),
        };
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::copy(daemon(), bin.join("layerfs-daemon")).unwrap();
        std::env::set_var("LAYERFS_BUILD", &build);
        let host = [("store", t("shop")), ("machine", t(HOST_MACHINE))];
        cli(&self.home, "store.attach", SdkValue::map(host));
    }
}

/// Workspace `w` of the daemon in Sandbox folder `sandbox`, as its mount
/// records it.
fn record_workspace(sandbox: &Path) -> PathBuf {
    let folder = sandbox.join("workspace");
    std::fs::create_dir_all(&folder).unwrap();
    let id = format!("{:064x}", 1);
    let path = folder.join(format!("{id}.json"));
    let point = sandbox.join("workspaces").join("w");
    let place = ("main", point.to_str().unwrap());
    WorkspaceRecord::mounted(id, Some("w"), ("api", "shop"), place, 1)
        .write(&path)
        .unwrap();
    path
}

fn deploy(runs: &Path) -> Deploy {
    Deploy {
        sandbox: Some("process".to_owned()),
        local_dir: Some(runs.display().to_string()),
        daemon: Some(daemon().display().to_string()),
        ..Deploy::default()
    }
}

/// A mount of Store `shop` of `home` as its record and saved login are now.
fn host(home: &Path, deploy: &Deploy) -> Host {
    let record = StoreRecord::read(home, "shop").unwrap().unwrap();
    let (postgresql, _) = send::reached(home, HOST_MACHINE, &record).unwrap();
    Host {
        home: home.to_path_buf(),
        store: "shop".to_owned(),
        project: "api".to_owned(),
        sandbox: Some("host".to_owned()),
        store_record: Some(record),
        store_path: None,
        deploy: Some(deploy.clone()),
        postgresql: Some(postgresql),
        message: Message::Absent,
        started: None,
        reach_hint: None,
        others: Vec::new(),
    }
}

fn daemon() -> PathBuf {
    if let Some(path) = std::env::var_os("LAYERFS_TEST_DAEMON") {
        return path.into();
    }
    let tests = std::env::current_exe().unwrap();
    let binary = tests.parent().unwrap().parent().unwrap();
    let binary = binary.join("layerfs-daemon");
    assert!(binary.is_file(), "build layerfs-daemon first");
    binary
}

#[cfg(feature = "tls")]
#[test]
fn hybrid_daemon_opens_the_same_store_and_recognizes_blob_credentials() {
    let Ok(endpoint) = std::env::var("LAYERFS_TEST_MINIO") else {
        eprintln!("NOT_RUN: LAYERFS_TEST_MINIO is unset");
        return;
    };
    let access = std::env::var("MINIO_ROOT_USER").unwrap();
    let secret = std::env::var("MINIO_ROOT_PASSWORD").unwrap();
    let config = format!("{endpoint}\nus-east-1\n{access}\n{secret}");
    let Some(fixture) = Fixture::connected("hybriddial", Some(&config)) else {
        return;
    };
    fixture.environment();
    let (started, first) = fixture.place(&fixture.host(), false).unwrap();
    assert!(started && first.alive());
    let (started, same) = fixture.place(&fixture.host(), false).unwrap();
    assert!(!started && first == same);
    let mut rotated = fixture.host();
    let pg = rotated.postgresql.as_mut().unwrap();
    let blob = pg.blob_config.as_mut().expect("private Hybrid setup");
    assert!(blob.ends_with(&secret));
    blob.push('x');
    let (started, next) = fixture.place(&rotated, false).unwrap();
    assert!(started && next.alive() && !first.alive());
}

#[test]
fn a_changed_login_replaces_the_daemon_once_its_server_is_reached() {
    let Some(fixture) = Fixture::new("login1277") else {
        return;
    };
    fixture.environment();
    let (started, first) = fixture.place(&fixture.host(), false).unwrap();
    assert!(started && first.alive());
    let (started, same) = fixture.place(&fixture.host(), true).unwrap();
    assert!(!started && same == first, "the login is the same");

    // another login: the idle daemon is ended and one of that login starts
    fixture.second_login();
    let (started, second) = fixture.place(&fixture.host(), false).unwrap();
    assert!(started && second.alive() && !first.alive());

    // an address nothing listens on, the daemon idle, then in use and forced
    let nothing = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed = nothing.local_addr().unwrap();
    drop(nothing);
    let mut unreached = fixture.host();
    let selection = unreached.postgresql.as_mut().unwrap();
    let user = &fixture.role.1;
    selection.url = Some(format!("postgresql://{user}:{SECRET}@{closed}/db"));
    let kept = |force: bool| {
        let refusal = fixture.place(&unreached, force).map(drop).unwrap_err();
        assert_eq!(refusal.code, "Unavailable", "{refusal:?}");
        assert!(refusal.message.contains("nothing was ended"), "{refusal:?}");
        assert!(!format!("{refusal:?}").contains(SECRET));
        let (started, now) = fixture.place(&fixture.host(), false).unwrap();
        assert!(!started && now == second && second.alive());
    };
    kept(false);
    let workspace = fixture.record_workspace();
    kept(true);
    assert!(workspace.is_file(), "what it holds is kept");

    // the first login again, in use: refused, then forced
    fixture.first_login();
    let refusal = fixture.place(&fixture.host(), false).unwrap_err();
    assert!(refusal.detail.get_bool(place::OTHER_LOGIN), "{refusal:?}");
    assert!(second.alive() && workspace.is_file());
    let (started, third) = fixture.place(&fixture.host(), true).unwrap();
    assert!(started && third.alive() && !second.alive());
    assert!(!workspace.exists(), "it ended with what it held");
}

/// The other process of the next test, run by [`Fixture::elsewhere`].
#[test]
#[ignore = "run by a_daemon_another_process_started_is_used_and_not_ended"]
fn another_process() {
    let given = |name: &str| std::env::var_os(format!("LAYERFS_TEST_LOGIN_{name}"));
    let (Some(home), Some(runs)) = (given("HOME"), given("RUNS")) else {
        return;
    };
    let home = PathBuf::from(home);
    if let (Some(address), Some(user)) = (given("ADDRESS"), given("USER")) {
        let args = [
            ("store", t("shop")),
            ("url", t(address.to_str().unwrap())),
            ("user", t(user.to_str().unwrap())),
            ("password", t(SECRET)),
        ];
        cli(&home, "store.connect", SdkValue::map(args));
    }
    let deploy = deploy(Path::new(&runs));
    let (_, started) = place::place(&host(&home, &deploy), 4, false).unwrap();
    assert!(started);
    if given("HOLDS").is_some() {
        record_workspace(&home.join("sandbox").join("host"));
    }
    println!("placed");
}

/// This process knows a daemon, one it started or one it only reached. Then
/// another process connects the Store with another login and mounts, which
/// replaces that daemon; or the daemon dies and another process mounts. The
/// next mount here is on the daemon that runs, which keeps what it holds.
#[test]
fn a_daemon_another_process_started_is_used_and_not_ended() {
    let Some(fixture) = Fixture::new("other1277") else {
        return;
    };
    fixture.environment();
    for (reached, connects) in [(false, true), (true, true), (false, false), (true, false)] {
        let case = format!("reached {reached}, another login {connects}");
        fixture.first_login();
        if reached {
            fixture.elsewhere(false, false);
        }
        let (started, first) = fixture.place(&fixture.host(), false).unwrap();
        assert_eq!(started, !reached, "{case}");
        if !connects {
            let pid = i32::try_from(first.pid).unwrap();
            let signal = nix::sys::signal::Signal::SIGKILL;
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), signal).unwrap();
        }
        fixture.elsewhere(connects, true);
        let theirs = fixture.daemon();
        assert!(theirs.alive() && theirs != first, "{case}");

        let (started, now) = fixture.place(&fixture.host(), false).unwrap();
        assert!(!started && now == theirs && theirs.alive(), "{case}");
        assert_eq!(discovery::workspaces(&fixture.folder).unwrap().len(), 1);
        layerfs_sandbox::lifecycle::serve::reclaim_daemon(&fixture.host(), "shop").unwrap();
    }
}

/// The mount holds the Sandbox folder's guard while it checks the server, so
/// one that takes the login and then says nothing is given up on: after the
/// URL's `connect_timeout` and 5 s more.
#[test]
fn a_server_silent_after_the_login_holds_the_mount_for_a_bounded_time() {
    let Some(fixture) = Fixture::new("silent1277") else {
        return;
    };
    fixture.environment();
    let silent = Arc::new(AtomicBool::new(true));
    let config = &fixture.database.pg.config;
    let way = crate::silent_server::silent_way(config, &silent, || ());
    let mut through = fixture.host();
    let (user, name) = (&fixture.role.1, &fixture.database.name);
    through.postgresql.as_mut().unwrap().url = Some(format!(
        "postgresql://{user}:{SECRET}@{way}/{name}?connect_timeout=1&sslmode=disable"
    ));
    let (_, first) = fixture.place(&fixture.host(), false).unwrap();
    let given_up = |running: &LocalProcess| {
        let asked = Instant::now();
        let refusal = fixture.place(&through, false).map(drop).unwrap_err();
        let took = asked.elapsed();
        assert_eq!(refusal.code, "Unavailable", "{refusal:?}");
        let said = "did not answer the check within 6 s";
        assert!(refusal.message.contains(said), "{refusal:?}");
        assert!(refusal.message.contains("nothing was ended"), "{refusal:?}");
        let (least, most) = (Duration::from_secs(6), Duration::from_secs(12));
        assert!(took >= least && took < most, "{took:?}");
        assert!(running.alive() && fixture.daemon() == *running);
    };
    given_up(&first);
    given_up(&first);
    // its connection closed: refused mounts leave nothing behind
    let since = Instant::now();
    while fixture.sessions() > 0 {
        assert!(since.elapsed() < Duration::from_secs(5), "a session stays");
        std::thread::sleep(Duration::from_millis(50));
    }

    // the server answers again, and the next mount is placed
    silent.store(false, Ordering::SeqCst);
    let (started, _) = fixture.place(&through, false).unwrap();
    assert!(started);
    let (started, direct) = fixture.place(&fixture.host(), false).unwrap();
    assert!(started);
    silent.store(true, Ordering::SeqCst);
    given_up(&direct);
}

/// The calls: `sandbox doctor` warns of the daemon of the earlier login until
/// a mount was placed on one that dials the present login, and `--force` over
/// a full daemon of the earlier login mounts, not refused for its capacity.
#[test]
fn a_forced_mount_over_a_full_daemon_of_an_earlier_login_settles_it() {
    let Some(fixture) = Fixture::new("full1277") else {
        return;
    };
    let _turn = crate::env::env_lock();
    fixture.callable();
    let one = [
        ("machine", t(HOST_MACHINE)),
        ("workspaces", SdkValue::Int(1)),
    ];
    cli(&fixture.home, "machine.update", SdkValue::map(one));

    // the Branch is not there: the daemon is placed, then refuses the mount
    let mount = |force: bool| {
        let args = SdkValue::map([
            ("project", t("shop/api")),
            ("branch", t("none")),
            ("host", SdkValue::Bool(true)),
            ("force", SdkValue::Bool(force)),
        ]);
        answer(&fixture.home, "workspace.mount", args).unwrap_err()
    };
    let warned = || {
        let args = SdkValue::map([("sandbox", t("host")), ("full", SdkValue::Bool(true))]);
        let report = cli(&fixture.home, "sandbox.doctor", args);
        format!("{report:?}").contains("daemon.login")
    };
    let refusal = mount(false);
    let code = refusal.detail.get_text("code");
    assert_eq!(code, Some("NoSuchBranch"), "{refusal:?}");
    let first = fixture.daemon();
    assert!(first.alive() && !warned());

    fixture.second_login();
    assert!(warned(), "the daemon was started with the earlier login");
    let workspace = fixture.record_workspace();
    let refusal = mount(false);
    assert!(refusal.detail.get_bool(place::OTHER_LOGIN), "{refusal:?}");
    assert!(first.alive() && warned());

    let refusal = mount(true);
    let code = refusal.detail.get_text("code");
    assert_eq!(code, Some("NoSuchBranch"), "{refusal:?}");
    assert!(!first.alive() && fixture.daemon().alive());
    assert!(!workspace.exists(), "it ended with what it held");
    assert!(!warned(), "the daemon that runs dials the present login");
}
