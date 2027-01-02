//! A host worker's held PostgreSQL read sessions (#819 P-B), driven in
//! process: the record orders login revisions, a panicking call gives its
//! slot back, a held session is checked as a Light check would, and a Store
//! with no session forgets its login.
//!
//! Needs a writable PostgreSQL server: set `LAYERFS_TEST_POSTGRES_URL` to a
//! libpq connection string or URL. Each test creates and drops its own
//! database. Without the variable it reports NOT_RUN. The sessions are
//! process-wide: run with `--test-threads 1`.
use layerfs_history::HistoryCatalogConfig;
use layerfs_home::disk;
use layerfs_home::names::ProjectRef;
use layerfs_persistence::{PostgresHandles, PostgresSelection};
use layerfs_protocol::sdk::{SdkCall, SdkValue};
use layerfs_storage::StoragePolicy;
use layerfs_store::admin::open::args::OpenArgs;
use layerfs_store::admin::record::store::StoreRecord;
use layerfs_store::backend::postgresql::pool;
use layerfs_store::data::project::init::run::{init, ProjectInit};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::server::{self, database_url};

const BINDING: &[u8] = b"held-sessions";
const INCARNATION: u64 = 7;

static NEXT: AtomicU64 = AtomicU64::new(0);

/// The held sessions are process-wide: one test at a time uses them, so
/// the file is safe under a plain `cargo test`.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|error| error.into_inner())
}

fn url() -> Option<String> {
    let url = std::env::var("LAYERFS_TEST_POSTGRES_URL").ok();
    if url.is_none() {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
    }
    url
}

/// A private test folder, removed when dropped, a panic included: a home
/// holds a saved login.
struct Temp(PathBuf);

impl std::ops::Deref for Temp {
    type Target = std::path::Path;
    fn deref(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn tempdir(tag: &str) -> Temp {
    let dir = std::env::temp_dir().join(format!(
        "layerfs-held-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    Temp(dir)
}

/// One disposable database with a Store schema of `binding`.
struct Database {
    source: String,
    name: String,
}

impl Database {
    fn create(source: &str) -> Self {
        let name = format!(
            "lfs_held_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let mut admin = postgres::Client::connect(source, postgres::NoTls).unwrap();
        admin
            .batch_execute(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"))
            .unwrap();
        admin
            .batch_execute(&format!("CREATE DATABASE {name}"))
            .unwrap();
        let database = Self {
            source: source.to_owned(),
            name,
        };
        database.schema(BINDING);
        database
    }

    fn url(&self) -> String {
        database_url(&self.source, &self.name)
    }

    /// A Store schema of `binding` at incarnation [`INCARNATION`].
    fn schema(&self, binding: &[u8]) {
        let made = PostgresHandles::create(
            &PostgresSelection::new(self.url(), "layerfs"),
            StoragePolicy::frozen_default(),
            &HistoryCatalogConfig {
                binding_key: binding.to_vec(),
                cursor_key: [71; 32],
                incarnation: INCARNATION,
            },
        )
        .unwrap();
        drop(made);
    }

    /// The schema dropped and made again elsewhere, at the same
    /// incarnation, for another binding.
    fn reinitialize(&self, binding: &[u8]) {
        let mut client = postgres::Client::connect(&self.url(), postgres::NoTls).unwrap();
        client.batch_execute("DROP SCHEMA layerfs CASCADE").unwrap();
        drop(client);
        self.schema(binding);
    }

    /// The process ids of the sessions, without the server's own workers. A
    /// closed session is among them until its process has ended, so two of
    /// these are never equal for sure: ask which are new.
    fn pids(&self) -> std::collections::BTreeSet<i32> {
        let mut admin = postgres::Client::connect(&self.source, postgres::NoTls).unwrap();
        let rows = admin
            .query(
                "SELECT pid FROM pg_stat_activity WHERE datname = $1 \
                 AND backend_type = 'client backend'",
                &[&self.name],
            )
            .unwrap();
        rows.iter().map(|row| row.get(0)).collect()
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        if let Ok(mut admin) = postgres::Client::connect(&self.source, postgres::NoTls) {
            let _ = admin.batch_execute(&format!(
                "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                self.name
            ));
        }
    }
}

/// Store `pgs` with project `app` on a fresh database, its record at login
/// revision `r1`, and the arguments a host worker opens it with.
fn connected(source: &str) -> (Database, Temp, OpenArgs) {
    let database = Database::create(source);
    let url = database.url();
    let home = tempdir("home");
    disk::ensure(&home).unwrap();
    // `store.connect`'s record shape: the address alone, the user in the
    // record, the password saved under the Store's name.
    let login = server::login(&url);
    layerfs_store::backend::postgresql::login::save(&home, "pgs", &login.password).unwrap();
    StoreRecord::connected("pgs", &login.address, &login.user, "layerfs", "local")
        .with("binding", SdkValue::Bytes(BINDING.to_vec()))
        .with("cursor", SdkValue::Bytes(vec![71; 32]))
        .with("login_revision", SdkValue::text("r1"))
        .write(&home)
        .unwrap();
    let folder = tempdir("folder");
    std::fs::write(folder.join("a.txt"), b"a\n").unwrap();
    let mut sink = |_| {};
    let mut events = layerfs_home::reply::events::Events::new(&mut sink);
    init(
        &home,
        &mut events,
        &ProjectInit {
            project: ProjectRef::parse("pgs/app").unwrap(),
            folder: folder.display().to_string(),
            timeout: Some(60_000),
        },
    )
    .expect("project.init on the PostgreSQL Store");
    let record = StoreRecord::read(&home, "pgs").unwrap().unwrap();
    let open = OpenArgs::of_record(&home, "pgs", &record)
        .unwrap()
        .with_project("app");
    (database, home, open)
}

fn ok(_: &layerfs_store_service::StoreService) -> layerfs_home::reply::outcome::Outcome {
    Ok(SdkValue::Null)
}

/// Passes connections on to the server `url` names while the flag is set, and
/// keeps every byte to itself while it is not, as a server that stands still;
/// with the flag, the same URL through it.
fn through(url: &str) -> (Arc<AtomicBool>, String) {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    let config: postgres::Config = url.parse().unwrap();
    let postgres::config::Host::Tcp(host) = &config.get_hosts()[0] else {
        panic!("a TCP server");
    };
    let server = format!("{host}:{}", config.get_ports()[0]);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let here = listener.local_addr().unwrap().to_string();
    let passes = Arc::new(AtomicBool::new(true));
    let (flag, to) = (passes.clone(), server.clone());
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let (client, server) = (client.unwrap(), TcpStream::connect(&to).unwrap());
            let ways = [(&client, &server), (&server, &client)];
            for (mut from, mut into) in
                ways.map(|(from, into)| (from.try_clone().unwrap(), into.try_clone().unwrap()))
            {
                let flag = flag.clone();
                std::thread::spawn(move || {
                    let mut bytes = [0; 8192];
                    while let Ok(read @ 1..) = from.read(&mut bytes) {
                        while !flag.load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        if into.write_all(&bytes[..read]).is_err() {
                            break;
                        }
                    }
                    let _ = into.shutdown(std::net::Shutdown::Both);
                });
            }
        }
    });
    (passes, url.replacen(&server, &here, 1))
}

/// A status asks for its Branch's head on the held session. A server that
/// falls silent ends that read in 2 s, with a session and without one; one
/// that answers keeps the session, also past the time the read had.
#[test]
fn the_head_of_a_silent_server_is_not_waited_for() {
    use layerfs_store::data::branch::{branch_named, head};
    let Some(source) = url() else { return };
    let _serial = serial();
    pool::close_idle(Duration::ZERO);
    let (database, _home, mut open) = connected(&source);
    let branch = branch_named(&open, "app", "main").unwrap();
    let (passes, address) = through(open.postgresql.as_ref().unwrap().url.as_ref().unwrap());
    open.postgresql.as_mut().unwrap().url = Some(address);
    let (sent, answers) = std::sync::mpsc::channel();
    let ask = || {
        let (sent, open) = (sent.clone(), open.clone());
        std::thread::spawn(move || sent.send(head(&open, branch)));
        answers.recv_timeout(Duration::from_secs(4))
    };
    let first = ask().unwrap().unwrap();
    let held = database.pids();
    std::thread::sleep(Duration::from_millis(2_500));
    assert_eq!(ask().unwrap().unwrap(), first);
    assert!(database.pids().is_subset(&held), "the session was kept");
    passes.store(false, Ordering::SeqCst);
    for _ in 0..2 {
        let silent = ask().expect("an answer while the server is silent");
        assert!(silent.is_err(), "{silent:?}");
    }
    passes.store(true, Ordering::SeqCst);
    assert_eq!(ask().unwrap().unwrap(), first);
}

#[test]
fn a_late_call_at_an_old_revision_leaves_the_current_sessions() {
    let Some(source) = url() else { return };
    let _serial = serial();
    // the sessions are process-wide: none of another test's are left
    pool::close_idle(Duration::ZERO);
    let (database, home, open) = connected(&source);
    pool::run(&home, "pgs", "r1", &open, ok).unwrap();
    assert_eq!(pool::counts().idle, 1);
    let before = database.pids();

    // admitted at r0 before the record moved to r1, served after
    let ran = AtomicBool::new(false);
    let late = pool::run(&home, "pgs", "r0", &open, |_| {
        ran.store(true, Ordering::SeqCst);
        Ok(SdkValue::Null)
    });
    assert_eq!(late.unwrap_err().code, "Conflict");
    assert!(!ran.load(Ordering::SeqCst), "nothing of the late call ran");

    // a retire naming the current revision changes nothing; an old one
    // closes nothing of the current login
    assert_eq!(pool::retire(&home, "pgs", "r1").unwrap(), 0);
    assert_eq!(pool::retire(&home, "pgs", "r0").unwrap(), 0);
    pool::run(&home, "pgs", "r1", &open, ok).unwrap();
    assert_eq!(pool::counts().idle, 1, "the r1 session is still held");
    assert!(database.pids().is_subset(&before), "no new login");

    // once the record moves on, the old login retires
    let record = StoreRecord::read(&home, "pgs").unwrap().unwrap();
    record
        .with("login_revision", SdkValue::text("r2"))
        .write(&home)
        .unwrap();
    assert_eq!(pool::retire(&home, "pgs", "r1").unwrap(), 1);
    assert_eq!(pool::counts().stores, 0, "nothing of the old login is kept");
}

#[test]
fn a_panicking_call_gives_its_session_slot_back() {
    let Some(source) = url() else { return };
    let _serial = serial();
    // the sessions are process-wide: none of another test's are left
    pool::close_idle(Duration::ZERO);
    let (_database, home, open) = connected(&source);
    for _ in 0..=pool::PER_STORE {
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pool::run(&home, "pgs", "r1", &open, |_| panic!("a call that panics"))
        }));
        assert!(panicked.is_err());
    }
    assert_eq!(pool::counts().lent, 0, "every slot came back");
    let (sent, received) = std::sync::mpsc::channel();
    let (home, open) = (Arc::new(home), Arc::new(open));
    std::thread::spawn(move || sent.send(pool::run(&home, "pgs", "r1", &open, ok)));
    let answer = received
        .recv_timeout(Duration::from_secs(20))
        .expect("a later call is served, not left waiting");
    answer.unwrap();
}

#[test]
fn a_reinitialized_schema_fails_the_held_session_check() {
    let Some(source) = url() else { return };
    let _serial = serial();
    // the sessions are process-wide: none of another test's are left
    pool::close_idle(Duration::ZERO);
    let (database, home, open) = connected(&source);
    pool::run(&home, "pgs", "r1", &open, ok).unwrap();
    // the same incarnation, another catalog
    database.reinitialize(b"another-binding");
    let ran = AtomicBool::new(false);
    let answer = pool::run(&home, "pgs", "r1", &open, |_| {
        ran.store(true, Ordering::SeqCst);
        Ok(SdkValue::Null)
    });
    assert!(
        !ran.load(Ordering::SeqCst),
        "no call is served from another catalog"
    );
    assert!(answer.is_err(), "the fresh open refuses the other binding");
    assert_eq!(pool::counts().stores, 0);
}

#[test]
fn a_store_with_no_session_forgets_its_login() {
    let Some(source) = url() else { return };
    let _serial = serial();
    // the sessions are process-wide: none of another test's are left
    pool::close_idle(Duration::ZERO);
    let (_database, home, open) = connected(&source);
    pool::run(&home, "pgs", "r1", &open, ok).unwrap();
    assert_eq!(pool::counts().stores, 1);
    assert_eq!(pool::close_idle(Duration::ZERO), 1);
    assert_eq!(pool::counts(), pool::Counts::default());
}

#[test]
fn reservations_keep_both_bounds_and_never_wait() {
    let Some(source) = url() else { return };
    let _serial = serial();
    // the sessions are process-wide: none of another test's are left
    pool::close_idle(Duration::ZERO);
    let (_database, home, open) = connected(&source);
    pool::run(&home, "pgs", "r1", &open, ok).unwrap();
    assert_eq!(pool::counts().idle, 1);
    // the first slot takes the idle session; three more are room
    let slots: Vec<_> = (0..pool::PER_STORE)
        .map(|_| pool::reserve(&home, "pgs").expect("a free slot"))
        .collect();
    assert_eq!(pool::counts().lent, pool::PER_STORE);
    assert_eq!(pool::counts().idle, 0);
    // a full Store answers at once, with no slot
    let began = std::time::Instant::now();
    assert!(pool::reserve(&home, "pgs").is_none());
    assert!(began.elapsed() < Duration::from_secs(1));
    let refused = pool::run(&home, "pgs", "r1", &open, ok).unwrap_err();
    assert_eq!(refused.code, "Unavailable");
    // unused slots go back, and the session one took is kept
    drop(slots);
    assert_eq!(pool::counts().lent, 0);
    assert_eq!(pool::counts().idle, 1);
    pool::close_idle(Duration::ZERO);
}

#[test]
fn three_stores_meet_the_process_bound_and_evict_idle_sessions() {
    let Some(source) = url() else { return };
    let _serial = serial();
    // the sessions are process-wide: none of another test's are left
    pool::close_idle(Duration::ZERO);
    let (_one, first, _) = connected(&source);
    let (two, second, open) = connected(&source);
    let (_three, third, _) = connected(&source);

    // Store two keeps three idle sessions: three calls at once
    let together = Arc::new(std::sync::Barrier::new(3));
    let (second, open) = (Arc::new(second), Arc::new(open));
    let calls: Vec<_> = (0..3)
        .map(|_| {
            let (home, open, together) = (second.clone(), open.clone(), together.clone());
            std::thread::spawn(move || {
                pool::run(&home, "pgs", "r1", &open, |_| {
                    together.wait();
                    Ok(SdkValue::Null)
                })
            })
        })
        .collect();
    for call in calls {
        call.join().unwrap().unwrap();
    }
    assert_eq!(pool::counts().idle, 3);

    // Store one takes its four slots; a fifth is refused at once
    let ones: Vec<_> = (0..pool::PER_STORE)
        .map(|_| pool::reserve(&first, "pgs").expect("a slot of Store one"))
        .collect();
    assert!(
        pool::reserve(&first, "pgs").is_none(),
        "the per-Store bound"
    );
    // Store three fills the process's eight; its next slot closes Store
    // two's least recently used idle session, without waiting
    let three = pool::reserve(&third, "pgs").expect("room under the bound");
    assert_eq!(pool::counts().lent + pool::counts().idle, pool::PER_PROCESS);
    let began = std::time::Instant::now();
    let evicting = pool::reserve(&third, "pgs").expect("an idle session evicted");
    assert!(began.elapsed() < Duration::from_secs(1));
    assert_eq!(
        pool::counts().idle,
        2,
        "one idle session of Store two closed"
    );
    drop(evicting);
    let end = std::time::Instant::now() + Duration::from_secs(10);
    while two.pids().len() != 2 && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(two.pids().len(), 2, "the evicted session's backend ended");
    // with no idle session left to close, a full process refuses at once
    let held: Vec<_> = (0..2)
        .map(|_| pool::reserve(&second, "pgs").expect("an idle session"))
        .collect();
    assert_eq!(pool::counts().idle, 0);
    assert_eq!(pool::counts().lent, pool::PER_PROCESS - 1);
    let last = pool::reserve(&third, "pgs").expect("the eighth slot");
    assert!(pool::reserve(&third, "pgs").is_none(), "the process bound");
    drop((ones, three, held, last));
    assert_eq!(pool::counts().lent, 0);
    pool::close_idle(Duration::ZERO);
}

/// A worker's `store.postgresql_read` of `/a.txt` in project `app`, as the
/// CLI sends it, at login revision `revision`.
fn read_at(home: &std::path::Path, revision: &str) -> layerfs_home::reply::outcome::Outcome {
    let saved = layerfs_store::backend::postgresql::login::read(home, "pgs")
        .unwrap()
        .expect("a saved login");
    let request = SdkValue::map([
        ("method", SdkValue::text("file.stat")),
        ("store", SdkValue::text("pgs")),
        ("project", SdkValue::text("app")),
        (
            "fields",
            SdkValue::map([
                ("branch", SdkValue::text("main")),
                ("path", SdkValue::text("/a.txt")),
            ]),
        ),
        ("login_revision", SdkValue::text(revision)),
        ("password", SdkValue::text(saved.password())),
    ]);
    layerfs_store::admin::host_worker::postgresql::serve(home, &request)
}

/// The check of a held session brings the call's first read, which may take
/// longer than the check itself may: the session answers it, and neither a
/// second session nor a second read is made of it.
#[test]
fn a_first_read_slower_than_the_check_keeps_its_session() {
    let Some(source) = url() else { return };
    let _serial = serial();
    pool::close_idle(Duration::ZERO);
    let (database, home, _open) = connected(&source);
    // the first call opens the session and prepares the statement
    let answer = read_at(&home, "r1").unwrap();
    assert_eq!(read_at(&home, "r1").unwrap(), answer);
    let limit = layerfs_persistence::READER_CHECK_TIMEOUT;
    let mut holder = postgres::Client::connect(&database.url(), postgres::NoTls).unwrap();
    let before = database.pids();
    let lock = "BEGIN; LOCK TABLE layerfs.layer_stack IN ACCESS EXCLUSIVE MODE";
    holder.batch_execute(lock).unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(limit + Duration::from_millis(1500));
        drop(holder);
    });
    let started = std::time::Instant::now();
    assert_eq!(read_at(&home, "r1").unwrap(), answer);
    assert!(started.elapsed() > limit, "the read had to wait");
    release.join().unwrap();
    assert!(database.pids().is_subset(&before), "no other session");
    assert_eq!(pool::counts().idle, 1, "the session is kept");
    pool::close_idle(Duration::ZERO);
}

#[test]
fn cancelled_postgresql_admission_cannot_renew_a_revision() {
    let home = tempdir("stopped");
    disk::ensure(&home).unwrap();
    StoreRecord::connected("pgs", "localhost", "user", "layerfs", "local")
        .with("login_revision", SdkValue::text("r1"))
        .write(&home)
        .unwrap();
    let op =
        layerfs_home::record::intent::Op::begin("store.upgrade", "check", SdkValue::Null).unwrap();
    let related = layerfs_store::Related {
        store_idle: idle,
        store_idle_except: None,
        can_remove_project: idle,
    };
    let stop = AtomicBool::new(true);
    let refusal = layerfs_store::backend::postgresql::family::begin(
        &home,
        "pgs",
        &op,
        related,
        Some(&stop),
        |_| Ok(()),
    )
    .unwrap_err();
    assert_eq!(refusal.code, "Stopped");
    let record = StoreRecord::of(&home, "pgs").unwrap();
    assert_eq!(record.login_revision(), Some("r1"));
    assert!(record.op().is_none());
}

#[test]
fn compaction_status_and_recovery_read_the_recorded_schema() {
    use layerfs_store::admin::record::{intent, leftovers};
    use layerfs_store::backend::postgresql::connect;

    let Some(source) = url() else { return };
    let _serial = serial();
    pool::close_idle(Duration::ZERO);
    let (database, home, _open) = connected(&source);
    let mut client = postgres::Client::connect(&database.url(), postgres::NoTls).unwrap();
    client
        .batch_execute("ALTER SCHEMA layerfs RENAME TO other")
        .unwrap();
    let artifact = format!("lfs_gc_{}", "ab".repeat(16));
    client
        .execute(
            "INSERT INTO other.gc_op \
             (id,generation,phase,scratch_schema,started_ms,artifact,pid,backend_start,op_id) \
             VALUES (1,7,'build',$1,1700000000000,$1,1,'gone',$2)",
            &[&artifact, &vec![0xab_u8; 16]],
        )
        .unwrap();
    let prior = layerfs_home::record::intent::Op::begin("store.move", "send", SdkValue::Null)
        .unwrap()
        .last_op("stopped", 42);
    let record = StoreRecord::of(&home, "pgs")
        .unwrap()
        .with("last_op", prior.clone())
        .with("schema", SdkValue::text("other"));
    record.write(&home).unwrap();
    let record = StoreRecord::of(&home, "pgs").unwrap();
    assert_eq!(
        connect::compact_status(&record).get_text("phase"),
        Some("build")
    );
    let op = intent::mark(&home, "pgs", intent::COMPACT, "mark", SdkValue::Null)
        .unwrap()
        .unwrap();
    intent::leave(&home, "pgs", &op, "lost reply").unwrap();
    let caller = leftovers::Caller::before(layerfs_store::Related {
        store_idle: idle,
        store_idle_except: None,
        can_remove_project: idle,
    });
    leftovers::clean(&home, "pgs", caller, None).unwrap();
    let record = StoreRecord::of(&home, "pgs").unwrap();
    assert!(record.op().is_none());
    // The older build is visible in the right schema but isn't our call.
    assert_eq!(record.field("last_op"), Some(&prior));
    assert_eq!(
        connect::compact_status(&record).get_text("phase"),
        Some("build")
    );
}

/// A compaction killed in its mark leaves this home's record and a label in
/// the Store. After a reboot nothing here can tell the label's owner from a
/// live one elsewhere. The Store key can: it refuses while the run's session
/// lives, and then the next compaction clears both.
#[test]
fn a_compaction_that_died_before_a_reboot_does_not_refuse_the_next() {
    use layerfs_history::{GcIntent, GcIntentKind, GcScopeKind, HistoryCatalog};
    use layerfs_store::admin::{maintenance::compact::compact_with, record::intent};

    let Some(source) = url() else { return };
    let _serial = serial();
    pool::close_idle(Duration::ZERO);
    let (database, home, _open) = connected(&source);
    let mut client = postgres::Client::connect(&database.url(), postgres::NoTls).unwrap();
    let mut one = |sql: &str| client.query_one(sql, &[]).unwrap();
    let catalog: Vec<u8> = one("SELECT catalog_id FROM layerfs.history_meta").get(0);
    let compact = || {
        let related = layerfs_store::Related {
            store_idle: idle,
            store_idle_except: None,
            can_remove_project: idle,
        };
        let mut sink = |_| {};
        let mut events = layerfs_home::reply::events::Events::new(&mut sink);
        compact_with(&home, &mut events, "pgs", related)
    };
    for (uncertain, code) in [(false, "Busy"), (true, "Unresolved")] {
        let op = intent::mark(&home, "pgs", intent::COMPACT, "mark", SdkValue::Null)
            .unwrap()
            .unwrap();
        intent::leave(&home, "pgs", &op, "lost reply").unwrap();
        let (kind, scope) = (GcIntentKind::Compaction, GcScopeKind::Store);
        let label = GcIntent::operation([7; 16], kind, scope, catalog.clone())
            .owned(Some("pid:1@1@ns:1"), Some("boot:0:another"));
        let selection = PostgresSelection::new(database.url(), "layerfs");
        let run = PostgresHandles::open_writable(&selection, BINDING, [71; 32]).unwrap();
        run.history.gc_register(&label).unwrap();
        if uncertain {
            one("UPDATE layerfs.gc_intent SET state='uncertain', uncertain=TRUE WHERE kind='compaction' RETURNING op_id");
        }
        let refused = compact().unwrap_err();
        assert_eq!(refused.code, code, "{refused:?}");

        drop(run);
        let end = std::time::Instant::now() + Duration::from_secs(20);
        let held = "SELECT count(*) FROM pg_locks WHERE locktype='advisory' AND \
                    database=(SELECT oid FROM pg_database WHERE datname=current_database())";
        while one(held).get::<_, i64>(0) > 0 {
            assert!(std::time::Instant::now() < end, "the session did not end");
            std::thread::sleep(Duration::from_millis(5));
        }
        compact().unwrap_or_else(|refusal| panic!("{code}: {refusal:?}"));
        let labels: i64 = one("SELECT count(*) FROM layerfs.gc_intent").get(0);
        assert_eq!(labels, 0, "{code}");
        assert!(StoreRecord::of(&home, "pgs").unwrap().op().is_none());
    }
}

#[test]
fn an_upgrade_renews_the_login_revision() {
    let Some(source) = url() else { return };
    let _serial = serial();
    // the sessions are process-wide: none of another test's are left
    pool::close_idle(Duration::ZERO);
    let (database, home, _open) = connected(&source);
    read_at(&home, "r1").expect("a read at r1");
    let held = database.pids();
    assert_eq!(pool::counts().idle, 1, "one held session");
    let op = layerfs_home::record::intent::Op::begin("upgrade", "check", SdkValue::Null).unwrap();
    let related = layerfs_store::Related {
        store_idle: idle,
        store_idle_except: None,
        can_remove_project: idle,
    };
    // the real upgrade's first step: `op` written, the revision renewed
    layerfs_store::backend::postgresql::family::begin(&home, "pgs", &op, related, None, |_| Ok(()))
        .unwrap();
    let record = StoreRecord::read(&home, "pgs").unwrap().unwrap();
    let renewed = record.login_revision().expect("a revision").to_owned();
    assert_ne!(renewed, "r1", "the upgrade renewed the login revision");
    // while `op` stands no read is admitted
    assert!(
        read_at(&home, &renewed).is_err(),
        "admitted during the upgrade"
    );
    // the upgrade ends (its `op` goes): a call admitted at the old revision
    // is refused `Conflict`, and the session held before it serves nothing
    record
        .without(layerfs_home::record::intent::FIELD)
        .write(&home)
        .unwrap();
    let late = read_at(&home, "r1").unwrap_err();
    assert_eq!(late.code, "Conflict", "{late:?}");
    read_at(&home, &renewed).expect("a read at the renewed revision");
    let end = std::time::Instant::now() + Duration::from_secs(10);
    let mut after = database.pids();
    while (after.len() != 1 || !after.is_disjoint(&held)) && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
        after = database.pids();
    }
    assert!(
        after.is_disjoint(&held),
        "a session held before the upgrade served"
    );
    assert_eq!(after.len(), 1, "one new session");
    assert_eq!(pool::counts().idle, 1, "and it is held");
    pool::close_idle(Duration::ZERO);
}

fn idle(_: &std::path::Path, _: &str) -> Result<(), layerfs_protocol::sdk::SdkRefusal> {
    Ok(())
}

#[test]
fn write_sessions_stay_apart_and_keep_half_of_each_bound_for_reads() {
    let Some(source) = url() else { return };
    let _serial = serial();
    // the sessions are process-wide: none of another test's are left
    pool::close_idle(Duration::ZERO);
    let (one, first, open) = connected(&source);
    let (_two, second, _) = connected(&source);
    let (_three, third, _) = connected(&source);

    // a read session never serves a write, nor a write session a read
    pool::run(&first, "pgs", "r1", &open, ok).unwrap();
    pool::run_write(&first, "pgs", "r1", &open, ok).unwrap();
    assert_eq!(pool::counts().idle, 2, "one session of each kind");
    let held = one.pids();
    pool::run_write(&first, "pgs", "r1", &open, ok).unwrap();
    pool::run(&first, "pgs", "r1", &open, ok).unwrap();
    assert!(
        one.pids().is_subset(&held),
        "each kind's held session served again"
    );
    assert_eq!(pool::counts().idle, 2);

    // a Store lends half its slots to writes; reads keep the rest
    let writes: Vec<_> = (0..pool::WRITES_PER_STORE)
        .map(|_| pool::reserve_write(&first, "pgs").expect("a write slot"))
        .collect();
    assert_eq!(pool::counts().writes, pool::WRITES_PER_STORE);
    assert!(
        pool::reserve_write(&first, "pgs").is_none(),
        "the Store's write share"
    );
    let reads: Vec<_> = (0..pool::PER_STORE - pool::WRITES_PER_STORE)
        .map(|_| pool::reserve(&first, "pgs").expect("a read slot"))
        .collect();
    assert!(
        pool::reserve(&first, "pgs").is_none(),
        "the per-Store bound"
    );
    drop(reads);

    // the process lends half its slots to writes
    let more: Vec<_> = (0..pool::WRITES_PER_PROCESS - pool::WRITES_PER_STORE)
        .map(|_| pool::reserve_write(&second, "pgs").expect("a write slot"))
        .collect();
    assert_eq!(pool::counts().writes, pool::WRITES_PER_PROCESS);
    assert!(
        pool::reserve_write(&third, "pgs").is_none(),
        "the process's write share"
    );
    let read = pool::reserve(&third, "pgs").expect("reads keep their share");
    drop((writes, more, read));
    assert_eq!(pool::counts().writes, 0);
    assert_eq!(pool::counts().lent, 0);

    // a Store at its bound with idle reads makes room for a write by
    // closing one of them
    let together = Arc::new(std::sync::Barrier::new(pool::PER_STORE - 1));
    let (home, args) = (Arc::new(first), Arc::new(open));
    let calls: Vec<_> = (0..pool::PER_STORE - 1)
        .map(|_| {
            let (home, args, together) = (home.clone(), args.clone(), together.clone());
            std::thread::spawn(move || {
                pool::run(&home, "pgs", "r1", &args, |_| {
                    together.wait();
                    Ok(SdkValue::Null)
                })
            })
        })
        .collect();
    for call in calls {
        call.join().unwrap().unwrap();
    }
    assert_eq!(
        pool::counts().idle,
        pool::PER_STORE,
        "three reads, one write"
    );
    let write = pool::reserve_write(&home, "pgs").expect("the idle write session");
    let other = pool::reserve_write(&home, "pgs").expect("room made by a read");
    assert_eq!(pool::counts().idle + pool::counts().lent, pool::PER_STORE);
    drop((write, other));
    pool::close_idle(Duration::ZERO);
    assert_eq!(pool::counts(), pool::Counts::default());
}

#[test]
fn held_sessions_run_at_most_one_pooler_probe_and_reuse_without_reconnecting() {
    let Some(source) = url() else { return };
    let _serial = serial();
    pool::close_idle(Duration::ZERO);
    let (database, home, open) = connected(&source);

    let mut read_probe_1 = 0u64;
    let mut read_connects_1 = 0u64;
    pool::run(&home, "pgs", "r1", &open, |service| {
        let d = service.opened.diagnostics().unwrap();
        read_probe_1 =
            d.writer.probe_connects + d.readers.iter().map(|r| r.probe_connects).sum::<u64>();
        read_connects_1 = d.writer.connects + d.readers.iter().map(|r| r.connects).sum::<u64>();
        Ok(SdkValue::Null)
    })
    .unwrap();
    assert_eq!(read_probe_1, 0, "held read session runs zero pooler probes");
    assert_eq!(read_connects_1, 1, "held read session opens one connection");

    let mut read_connects_2 = 0u64;
    pool::run(&home, "pgs", "r1", &open, |service| {
        let d = service.opened.diagnostics().unwrap();
        read_connects_2 = d.writer.connects + d.readers.iter().map(|r| r.connects).sum::<u64>();
        Ok(SdkValue::Null)
    })
    .unwrap();
    assert_eq!(
        read_connects_2, read_connects_1,
        "reused held read session opens zero new connections"
    );

    let mut write_probe_1 = 0u64;
    let mut write_connects_1 = 0u64;
    pool::run_write(&home, "pgs", "r1", &open, |service| {
        let d = service.opened.diagnostics().unwrap();
        write_probe_1 =
            d.writer.probe_connects + d.readers.iter().map(|r| r.probe_connects).sum::<u64>();
        write_connects_1 = d.writer.connects + d.readers.iter().map(|r| r.connects).sum::<u64>();
        Ok(SdkValue::Null)
    })
    .unwrap();
    assert!(
        write_probe_1 <= 1,
        "held write session runs at most one pooler probe, got {write_probe_1}"
    );
    let held = database.pids();

    let mut write_probe_2 = 0u64;
    let mut write_connects_2 = 0u64;
    pool::run_write(&home, "pgs", "r1", &open, |service| {
        let d = service.opened.diagnostics().unwrap();
        write_probe_2 =
            d.writer.probe_connects + d.readers.iter().map(|r| r.probe_connects).sum::<u64>();
        write_connects_2 = d.writer.connects + d.readers.iter().map(|r| r.connects).sum::<u64>();
        Ok(SdkValue::Null)
    })
    .unwrap();
    assert_eq!(
        write_probe_2, write_probe_1,
        "reused held write session runs zero extra pooler probes"
    );
    assert_eq!(
        write_connects_2, write_connects_1,
        "reused held write session opens zero new connections"
    );
    // a new session would count one connection of its own too
    assert!(database.pids().is_subset(&held), "no new session");
    pool::close_idle(Duration::ZERO);
}

const LIMITED: &str = "LAYERFS_TEST_LIMITED_WRITES";

/// The child of [`a_write_whose_overlay_broke_refuses_no_later_write`], under a
/// file size limit with `SIGXFSZ` ignored: a large change breaks its overlay,
/// and the next write is served.
#[test]
fn limited_writes_child() {
    if std::env::var_os(LIMITED).is_none() {
        return;
    }
    let _serial = serial();
    let (_database, home, open) = connected(&url().unwrap());
    let call = |method: &str, fields: SdkValue| {
        let call = SdkCall {
            method: method.to_owned(),
            args: fields,
        };
        pool::run_write(&home, "pgs", "r1", &open, |service| {
            layerfs_store_service::methods::call(service, &call)
        })
    };
    let fork = [
        ("project", SdkValue::text("app")),
        ("name", SdkValue::text("work")),
        ("from", SdkValue::text("main")),
    ];
    call("branch.fork", SdkValue::map(fork)).unwrap();
    let write = |bytes: Vec<u8>| {
        let fields = [
            ("project", SdkValue::text("app")),
            ("branch", SdkValue::text("work")),
            ("path", SdkValue::text("/n")),
            ("bytes", SdkValue::Bytes(bytes)),
        ];
        call("file.write", SdkValue::map(fields))
    };
    write(b"one".to_vec()).unwrap();
    let broken = write(vec![7; 16 << 20]).unwrap_err();
    println!("BROKEN {} {}", broken.code, broken.message);
    write(b"two".to_vec()).unwrap();
    println!("SERVED");
}

#[test]
fn a_write_whose_overlay_broke_refuses_no_later_write() {
    if url().is_none() {
        return;
    }
    // `ulimit -f` counts blocks of 512 bytes. An ignored SIGXFSZ stays
    // ignored after exec: the write is refused and the child lives.
    let child = std::process::Command::new("sh")
        .arg("-c")
        .arg("ulimit -f 8192 && trap '' XFSZ && exec \"$0\" \"$@\"")
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", "held_sessions::limited_writes_child"])
        .arg("--nocapture")
        .env(LIMITED, "1")
        .output()
        .unwrap();
    let output = [child.stdout, child.stderr].concat();
    let output = String::from_utf8_lossy(&output);
    assert!(
        child.status.success() && output.contains("BROKEN Failed") && output.contains("SERVED"),
        "{output}"
    );
}
