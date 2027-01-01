//! `store connect` of a PostgreSQL Store changes its address, user,
//! password or `synchronous_commit` only while nothing uses the Store
//! (owner 2026-12-28, layerfs-project#542), with real daemons in this
//! host's environment and a real server: refused `InUse` while its daemon
//! runs or another process holds it, let in for the same values, for the
//! first password of a home that holds none, and once the daemon is gone.
//! A mount uses the daemon that runs as it is and asks the server nothing
//! for it; a mount and a connect at once end with one login. A process that
//! knew an earlier daemon of the Store uses the one another process started
//! since, and does not end it.
//!
//! Needs `LAYERFS_TEST_POSTGRES_URL` with CREATEDB and CREATEROLE, a non-root
//! identity and the built daemon. Nothing is mounted, so no FUSE is needed.
use crate::postgres_url::TestDatabase;
use layerfs_api::Client;
use layerfs_home::names::HOST_MACHINE;
use layerfs_os::process::LocalProcess;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::record::reopen::recorded_process;
use layerfs_sandbox::record::{discovery, WorkspaceRecord};
use layerfs_sandbox::route::machine::{send, Deploy, Host, Message};
use layerfs_sandbox::route::place;
use layerfs_store::admin::record::store::StoreRecord;
use postgres::NoTls;
use std::path::{Path, PathBuf};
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
        // the daemon of a call (`callable`) runs from the build's folder, which this
        // host does not name: its reclaim leaves that process, so it is ended here
        let record = discovery::daemon_record(&self.folder, "shop");
        let record = record.ok().flatten();
        let daemon = record.and_then(|record| recorded_process(&record).ok());
        let host = self.host();
        let _ = layerfs_sandbox::lifecycle::serve::reclaim_daemon(&host, "shop");
        if let Some(daemon) = daemon.filter(|daemon| daemon.alive()) {
            let pid = nix::unistd::Pid::from_raw(daemon.pid as i32);
            let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL);
        }
        let _ = std::fs::remove_dir_all(&self.scratch);
        layerfs_api::close();
    }
}

impl Fixture {
    /// `None` where no server is given or the daemon cannot run.
    pub(crate) fn new(tag: &str) -> Option<Self> {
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
        fixture.first_login();
        let folder = ("folder", t(source.to_str().unwrap()));
        let init = SdkValue::map([("project", t("shop/api")), folder]);
        cli(&fixture.home, "project.init", init);
        Some(fixture)
    }

    /// `store connect` of Store `shop` at its address as `user`, with
    /// `password` and `synchronous_commit` when given.
    fn try_connect(
        &self,
        user: &str,
        password: Option<&str>,
        sync: Option<&str>,
    ) -> Result<SdkValue, SdkRefusal> {
        let mut args = vec![
            ("store".to_owned(), t("shop")),
            ("url".to_owned(), t(&self.database.pg.address)),
            ("user".to_owned(), t(user)),
        ];
        let given = [("password", password), ("synchronous_commit", sync)];
        for (name, value) in given {
            args.extend(value.map(|value| (name.to_owned(), t(value))));
        }
        answer(&self.home, "store.connect", SdkValue::Map(args))
    }

    fn try_first(&self) -> Result<SdkValue, SdkRefusal> {
        let pg = &self.database.pg;
        self.try_connect(&pg.user, Some(&pg.password), None)
    }

    fn try_second(&self) -> Result<SdkValue, SdkRefusal> {
        self.try_connect(&self.role.1, Some(SECRET), None)
    }

    pub(crate) fn first_login(&self) {
        self.try_first().unwrap();
    }

    pub(crate) fn second_login(&self) {
        self.try_second().unwrap();
    }

    /// The user the Store's record names.
    fn user(&self) -> String {
        let record = StoreRecord::read(&self.home, "shop").unwrap().unwrap();
        record.text("user").unwrap().to_owned()
    }

    /// The user the running daemon of Store `shop` dials, read from its
    /// private setup file.
    fn daemon_user(&self) -> String {
        use layerfs_protocol::provision::daemon_setup::DaemonSetup;
        let record = discovery::daemon_record(&self.folder, "shop")
            .unwrap()
            .unwrap();
        let folder = PathBuf::from(record.directory().unwrap());
        let config = layerfs_sandbox::spawn::LocalPaths::at(folder).config;
        let setup = DaemonSetup::decode(&std::fs::read(config).unwrap()).unwrap();
        let layerfs_protocol::DaemonStore::Postgres { url, .. } = setup.store else {
            panic!("a PostgreSQL daemon");
        };
        let config: postgres::Config = url.parse().unwrap();
        config.get_user().unwrap().to_owned()
    }

    /// Ends the running daemon of Store `shop` and waits until it is gone.
    fn kill_daemon(&self) {
        let daemon = self.daemon();
        let pid = nix::unistd::Pid::from_raw(i32::try_from(daemon.pid).unwrap());
        nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL).unwrap();
        // it dies after the signal: until then a mount finds it alive
        let deadline = Instant::now() + Duration::from_secs(10);
        let pause = Duration::from_millis(1);
        layerfs_os::process::wait_while(deadline, pause, || !daemon.gone());
        assert!(daemon.gone());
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
        let mut child = self.other();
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

    /// [`another_process`], run with this fixture's home.
    fn other(&self) -> std::process::Command {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        let test = "connect_in_use::another_process";
        child.args(["--exact", test, "--ignored", "--nocapture"]);
        child.env("LAYERFS_TEST_LOGIN_HOME", &self.home);
        child.env("LAYERFS_TEST_LOGIN_RUNS", self.scratch.join("runs"));
        child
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

/// `refusal` is a connect's `InUse` for what uses Store `shop`, naming
/// `said` and the safe way through, and no password.
fn in_use(refusal: SdkRefusal, said: &str) {
    assert_eq!(refusal.code, "InUse", "{refusal:?}");
    let message = &refusal.message;
    for words in [said, "change only while nothing uses it", "--force` loses"] {
        assert!(message.contains(words), "{words}: {message}");
    }
    assert!(!format!("{refusal:?}").contains(SECRET), "{refusal:?}");
}

/// A host mount through the call, of a Branch that is not there: its
/// daemon is placed and recorded, then refuses the mount.
fn mount_host(home: &Path) -> SdkRefusal {
    let args = SdkValue::map([
        ("project", t("shop/api")),
        ("branch", t("none")),
        ("host", SdkValue::Bool(true)),
    ]);
    let refusal = answer(home, "workspace.mount", args).unwrap_err();
    let code = refusal.detail.get_text("code");
    assert_eq!(code, Some("NoSuchBranch"), "{refusal:?}");
    refusal
}

/// The table of `store connect` of a used Store: refused while the host
/// daemon runs, for another login and for another `synchronous_commit`
/// alone; let in for the same values and for the first password of a home
/// that holds none; let in once the daemon is gone, whose next mount starts
/// one of the new login.
#[test]
fn a_change_is_refused_while_the_daemon_runs_and_let_in_once_it_is_gone() {
    let Some(fixture) = Fixture::new("inuse542") else {
        return;
    };
    let _turn = crate::env::env_lock();
    fixture.callable();
    mount_host(&fixture.home);
    let first = fixture.daemon();
    assert!(first.alive());
    let user = fixture.user();

    in_use(fixture.try_second().unwrap_err(), "running Sandboxes: host");
    let sync = fixture.try_connect(&user, None, Some("on"));
    in_use(sync.unwrap_err(), "running Sandboxes: host");
    assert_eq!(fixture.user(), user);
    // the same values: let in
    fixture.first_login();
    fixture.try_connect(&user, None, None).unwrap();
    // a home that lost its password takes it back, while the daemon runs
    layerfs_store::backend::postgresql::login::forget(&fixture.home, "shop").unwrap();
    fixture.first_login();
    mount_host(&fixture.home);
    assert!(
        first.alive() && fixture.daemon() == first,
        "nothing was ended"
    );

    // gone: the host environment holds the Store no longer
    fixture.kill_daemon();
    fixture.second_login();
    assert_eq!(fixture.user(), fixture.role.1);
    mount_host(&fixture.home);
    let second = fixture.daemon();
    assert!(second.alive() && second != first);
    assert_eq!(fixture.daemon_user(), fixture.role.1, "one login");
}

/// The other process of the tests here, run by [`Fixture::other`]: it holds
/// the Store's lease until a file says to stop, or connects and mounts.
#[test]
#[ignore = "run by the tests of this file"]
fn another_process() {
    let given = |name: &str| std::env::var_os(format!("LAYERFS_TEST_LOGIN_{name}"));
    let (Some(home), Some(runs)) = (given("HOME"), given("RUNS")) else {
        return;
    };
    let home = PathBuf::from(home);
    if let Some(stop) = given("LEASE_UNTIL") {
        let lease = layerfs_store::admin::open::lease::hold(&home, "shop").unwrap();
        println!("held");
        let deadline = Instant::now() + Duration::from_secs(60);
        let stop = PathBuf::from(stop);
        layerfs_os::process::wait_while(deadline, Duration::from_millis(5), || !stop.exists());
        lease.release().unwrap();
        return;
    }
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

/// Another live process that holds the Store (its lease) refuses a change,
/// naming its pid; once it lets go the change is saved.
#[test]
fn another_process_holding_the_store_refuses_a_change() {
    let Some(fixture) = Fixture::new("lease542") else {
        return;
    };
    let stop = fixture.scratch.join("stop");
    let mut child = fixture.other();
    child.env("LAYERFS_TEST_LOGIN_LEASE_UNTIL", &stop);
    child.stdout(std::process::Stdio::piped());
    let mut child = child.spawn().unwrap();
    let holders = || layerfs_store::admin::open::lease::holders(&fixture.home, "shop").unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    layerfs_os::process::wait_while(deadline, Duration::from_millis(5), || holders().is_empty());
    let held = holders();
    let refused = fixture.try_second();
    std::fs::write(&stop, b"").unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(held, [child.id()]);
    in_use(
        refused.unwrap_err(),
        &format!("open in process {}", child.id()),
    );
    fixture.second_login();
    assert_eq!(fixture.user(), fixture.role.1);
}

/// This process knows a daemon, one it started or one it only reached. Then
/// the daemon dies, and another process mounts, having connected the Store
/// with another login (let in: nothing holds it) or not. The next mount here
/// is on the daemon that runs, which keeps what it holds.
#[test]
fn a_daemon_another_process_started_is_used_and_not_ended() {
    let Some(fixture) = Fixture::new("other542") else {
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
        fixture.kill_daemon();
        // this process's idle copies hold the Store no longer
        layerfs_store::admin::open::close::close_idle(Duration::ZERO);
        fixture.elsewhere(connects, true);
        let theirs = fixture.daemon();
        assert!(theirs.alive() && theirs != first, "{case}");

        let (started, now) = fixture.place(&fixture.host(), false).unwrap();
        assert!(!started && now == theirs && theirs.alive(), "{case}");
        assert_eq!(discovery::workspaces(&fixture.folder).unwrap().len(), 1);
        assert_eq!(fixture.daemon_user(), fixture.user(), "{case}: one login");
        layerfs_sandbox::lifecycle::serve::reclaim_daemon(&fixture.host(), "shop").unwrap();
    }
}

/// A mount of a Store whose daemon runs asks the server nothing for its
/// login: one that carries an address nothing listens on is placed on the
/// running daemon at once, `force` or not, and the server sees no new
/// session of the daemon's login.
#[test]
fn a_mount_on_the_running_daemon_asks_no_server() {
    let Some(fixture) = Fixture::new("noask542") else {
        return;
    };
    fixture.environment();
    fixture.second_login();
    let (started, daemon) = fixture.place(&fixture.host(), false).unwrap();
    assert!(started);
    let nothing = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed = nothing.local_addr().unwrap();
    drop(nothing);
    let mut unreached = fixture.host();
    let user = &fixture.role.1;
    let selection = unreached.postgresql.as_mut().unwrap();
    selection.url = Some(format!("postgresql://{user}:{SECRET}@{closed}/db"));
    let sessions = fixture.sessions();
    for (host, force) in [
        (&unreached, false),
        (&unreached, true),
        (&fixture.host(), false),
    ] {
        let asked = Instant::now();
        let (started, now) = fixture.place(host, force).unwrap();
        let took = asked.elapsed();
        println!("PLACE_REUSE_US {} force={force}", took.as_micros());
        assert!(!started && now == daemon, "the daemon that runs is used");
        assert!(took < Duration::from_secs(1), "{took:?}");
    }
    assert_eq!(fixture.sessions(), sessions, "no new session");
}

/// A host mount (through the call) and a change of the Store's login run
/// at once, or one after the other's step: the connect is refused while the
/// mount holds the Store, or the mount starts its daemon with what the
/// connect saved. Either way the daemon that runs dials the login the record
/// names.
#[test]
fn a_mount_and_a_connect_at_once_end_with_one_login() {
    let Some(fixture) = Fixture::new("race542") else {
        return;
    };
    let _turn = crate::env::env_lock();
    fixture.callable();
    let mut outcomes = Vec::new();
    // started together; the mount once the connect is answered; the connect
    // once the mount wrote its daemon entry
    let orders = [
        "together", "together", "connect", "mount", "together", "connect",
    ];
    for (round, order) in orders.into_iter().enumerate() {
        if discovery::daemon_record(&fixture.folder, "shop")
            .unwrap()
            .is_some()
        {
            fixture.kill_daemon();
        }
        // nothing uses the Store: the check forgets the gone daemon
        layerfs_sandbox::status::inventory::store_idle(&fixture.home, "shop").unwrap();
        let to_second = fixture.user() != fixture.role.1;
        // the host record's daemon entry of the Store, written by a mount
        // under the home lock
        let entry = || {
            let record = layerfs_sandbox::record::SandboxRecord::read(&fixture.home, "host");
            (record.unwrap()).is_some_and(|record| record.daemon_of("shop").is_some())
        };
        assert!(!entry(), "round {round}: no entry before the mount");
        let answered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let home = fixture.home.clone();
        let waits = std::sync::Arc::clone(&answered);
        let mounting = std::thread::spawn(move || {
            if order == "connect" {
                let deadline = Instant::now() + Duration::from_secs(30);
                let pause = Duration::from_millis(1);
                let ordering = std::sync::atomic::Ordering::SeqCst;
                layerfs_os::process::wait_while(deadline, pause, || !waits.load(ordering));
            }
            mount_host(&home)
        });
        if order == "mount" {
            let deadline = Instant::now() + Duration::from_secs(30);
            layerfs_os::process::wait_while(deadline, Duration::from_millis(1), || !entry());
        }
        let connected = match to_second {
            true => fixture.try_second(),
            false => fixture.try_first(),
        };
        answered.store(true, std::sync::atomic::Ordering::SeqCst);
        mounting.join().unwrap();
        match (order, &connected) {
            ("connect", connected) => assert!(connected.is_ok(), "{connected:?}"),
            ("mount", connected) => assert!(connected.is_err(), "{connected:?}"),
            _ => {}
        }
        if let Err(refusal) = &connected {
            assert_eq!(refusal.code, "InUse", "{refusal:?}");
        }
        assert_eq!(
            fixture.daemon_user(),
            fixture.user(),
            "round {round}: one login"
        );
        outcomes.push(connected.is_ok());
    }
    println!("RACE_CONNECT_LET_IN {outcomes:?}");
}

/// Two host mounts of Store `shop` at once: the first adds the daemon
/// entry the second finds, then is refused before placement and drops it.
/// While the second holds the host mount lock, a change of the login and a
/// disconnect are both `InUse`; once it returns they are let in.
#[test]
fn a_refused_host_mount_leaves_the_store_held_by_the_other_one() {
    use layerfs_home::names::HOST_ENVIRONMENT;
    use layerfs_sandbox::lifecycle::host_mount;
    use layerfs_sandbox::record::{DaemonEntry, SandboxRecord};
    let Some(fixture) = Fixture::new("twomount542") else {
        return;
    };
    let _turn = crate::env::env_lock();
    let home = fixture.home.as_path();
    let record = format!(
        r#"{{"v":1,"layout":5,"name":"{HOST_ENVIRONMENT}","id":"{HOST_ENVIRONMENT}","machine":"{HOST_MACHINE}","daemons":[]}}"#
    );
    let record = layerfs_home::json::parse(&record).unwrap();
    let path = layerfs_home::disk::paths::sandbox_record(home, HOST_ENVIRONMENT);
    layerfs_home::disk::write_record(&path, &record).unwrap();
    let read = || {
        SandboxRecord::read(home, HOST_ENVIRONMENT)
            .unwrap()
            .unwrap()
    };
    // as `workspace mount --host` admits itself and settles its entry
    let admit = || {
        let _lock = layerfs_home::lock::home::take(home).unwrap();
        let mount = host_mount::begin(home).unwrap();
        let _sandbox = layerfs_sandbox::record::lock(home, HOST_ENVIRONMENT).unwrap();
        let added = read().daemon_of("shop").is_none();
        if added {
            let entry = DaemonEntry::pending("shop");
            read().with_daemon_entry(entry).write(home).unwrap();
        }
        (mount, added)
    };
    let (first, added) = admit();
    let (second, also) = admit();
    assert!(added && !also);
    {
        let _lock = layerfs_home::lock::home::take(home).unwrap();
        let _sandbox = layerfs_sandbox::record::lock(home, HOST_ENVIRONMENT).unwrap();
        let settled = read().after_mount("shop", 4, (Some(false), true));
        settled.unwrap().write(home).unwrap();
    }
    drop(first);
    assert!(read().daemon_of("shop").is_none(), "the first dropped it");
    let user = fixture.user();
    in_use(fixture.try_second().unwrap_err(), "running Sandboxes: host");
    let disconnect = answer(
        home,
        "store.disconnect",
        SdkValue::map([("store", t("shop"))]),
    );
    assert_eq!(disconnect.unwrap_err().code, "InUse");
    assert_eq!(fixture.user(), user, "nothing was saved");
    drop(second);
    fixture.second_login();
    assert_eq!(fixture.user(), fixture.role.1);
}

/// A Sandbox on another machine that records a daemon of the Store holds it
/// against a change of its login, whether or not that machine answers:
/// nothing is asked. Once the Sandbox is gone the change is saved.
#[test]
fn a_sandbox_on_another_machine_refuses_a_change() {
    let Some(fixture) = Fixture::new("remote542") else {
        return;
    };
    let _turn = crate::env::env_lock();
    let home = fixture.home.as_path();
    let write = |path: PathBuf, text: &str| {
        let value = layerfs_home::json::parse(text).unwrap();
        layerfs_home::disk::write_record(&path, &value).unwrap();
    };
    use layerfs_home::disk::paths;
    write(
        paths::machine_record(home, "dev"),
        r#"{"platform":"lima","vm_name":"layerfs-00000000-dev"}"#,
    );
    write(
        paths::sandbox_record(home, "s1"),
        r#"{"v":1,"layout":5,"name":"s1","id":"s1","machine":"dev","daemons":[{"store":"shop","state":"started"}]}"#,
    );
    let user = fixture.user();
    in_use(fixture.try_second().unwrap_err(), "running Sandboxes: s1");
    assert_eq!(fixture.user(), user);
    std::fs::remove_dir_all(paths::sandbox_dir(home, "s1")).unwrap();
    let _ = std::fs::remove_file(paths::sandbox_record(home, "s1"));
    fixture.second_login();
    assert_eq!(fixture.user(), fixture.role.1);
}

/// A call that resolved the Store's record before `store connect` changed
/// its login (here to another role with the same password, which the old
/// address and user would still log in with) dials what the record it reads
/// under its lease names. A later call of the same values reuses that
/// session: the server sees only the new role.
#[test]
fn a_call_resolved_before_a_login_change_dials_the_new_login() {
    use layerfs_store::data::{Page, StoreOp};
    let Some(fixture) = Fixture::new("stale542") else {
        return;
    };
    let _turn = crate::env::env_lock();
    let home = fixture.home.as_path();
    let old = Role(
        fixture.role.0.clone(),
        format!("{}_a", fixture.database.name),
    );
    let create = format!("CREATE ROLE {} SUPERUSER LOGIN PASSWORD '{SECRET}'", old.1);
    old.0
        .connect(NoTls)
        .unwrap()
        .batch_execute(&create)
        .unwrap();
    fixture.try_connect(&old.1, Some(SECRET), None).unwrap();
    let stale = layerfs_store::admin::route::resolve::target(home, "shop/api").unwrap();
    fixture.second_login();
    let list = |target: &layerfs_store::admin::route::resolve::Target| {
        let op = StoreOp::ListBranches {
            name: None,
            page: Page::default(),
        };
        let mut sink = |_| {};
        let mut events = layerfs_home::reply::events::Events::new(&mut sink);
        layerfs_store::admin::route::call::store_call(home, &mut events, target, &op)
    };
    list(&stale).unwrap();
    // the same values again, then a call resolved now
    fixture.second_login();
    let now = layerfs_store::admin::route::resolve::target(home, "shop/api").unwrap();
    list(&now).unwrap();
    let sessions = |role: &str| -> i64 {
        let sql = "SELECT count(*) FROM pg_stat_activity WHERE usename = $1 AND datname = $2";
        let mut admin = old.0.connect(NoTls).unwrap();
        let row = admin.query_one(sql, &[&role, &fixture.database.name]);
        row.unwrap().get(0)
    };
    // a session the connects' own checks closed leaves the list once its
    // backend exits
    let deadline = Instant::now() + Duration::from_secs(5);
    layerfs_os::process::wait_while(deadline, Duration::from_millis(20), || sessions(&old.1) > 0);
    assert_eq!(sessions(&old.1), 0, "no session of the earlier role");
    assert!(sessions(&fixture.role.1) > 0, "the new role's session");
    layerfs_api::close();
}
