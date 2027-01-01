//! `store connect` of a connected PostgreSQL Store changes its address,
//! user, password or `synchronous_commit` only while nothing uses it (owner
//! 2026-12-28, layerfs-project#542): under the home and Store locks it runs
//! the check `store disconnect` runs (`Related::store_idle`, here a stand-in
//! the test turns on and off) and refuses `InUse`, naming what uses it and
//! the safe way through. The same values are always let in; so is the first
//! password of a home that holds none, its address, user and setting
//! unchanged. A connect that another one saved over while it was checked is
//! `Conflict`. A long-lived process reopens its open Store at a new login.
//!
//! Needs a writable PostgreSQL server with CREATEDB and CREATEROLE: set
//! `LAYERFS_TEST_POSTGRES_URL`. Without the variable it reports NOT_RUN.
use layerfs_home::names::StoreName;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store::admin::open::args::OpenArgs;
use layerfs_store::admin::open::{cache, close};
use layerfs_store::admin::record::store::StoreRecord;
use layerfs_store::backend::postgresql::connect::{connect, prepare, StoreConnect};
use layerfs_store::backend::postgresql::login;
use layerfs_store::Related;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::server::{self, database_url};

static NEXT: AtomicU64 = AtomicU64::new(0);

fn unique(tag: &str) -> String {
    format!(
        "lfs_in_use_{tag}_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// The stand-in users of a Store: `InUse` while `<home>/busy` exists, as
/// `store disconnect`'s check words it.
const USED: Related = Related {
    store_idle: |home, store| match home.join("busy").exists() {
        true => Err(layerfs_home::reply::outcome::refused(
            "InUse",
            format!("Store {store} has running Sandboxes: s1"),
        )),
        false => Ok(()),
    },
    store_idle_except: None,
    can_remove_project: |_, _| Ok(()),
};

/// Store `pg` of a new home, connected to a database of its own as role
/// `role` with password `one`.
struct Fixture {
    source: String,
    database: String,
    role: String,
    address: String,
    home: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Option<Self> {
        let Ok(source) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
            crate::not_run::not_run("LAYERFS_TEST_POSTGRES_URL is unset");
            return None;
        };
        let database = unique(tag);
        let role = format!("{database}_r");
        let mut admin = postgres::Client::connect(&source, postgres::NoTls).unwrap();
        admin
            .batch_execute(&format!("CREATE DATABASE {database}"))
            .unwrap();
        let create = format!("CREATE ROLE {role} SUPERUSER LOGIN PASSWORD 'one'");
        admin.batch_execute(&create).unwrap();
        let address = server::login(&database_url(&source, &database)).address;
        let home = std::env::temp_dir().join(unique(&format!("home_{tag}")));
        let _ = std::fs::remove_dir_all(&home);
        layerfs_home::disk::layout::create(&home).unwrap();
        let fixture = Self {
            source,
            database,
            role,
            address,
            home,
        };
        connect(&fixture.home, &fixture.request(Some("one"), None)).unwrap();
        Some(fixture)
    }

    /// A connect of `pg` at its address as its role, with `password` and
    /// `synchronous_commit` when given.
    fn request(&self, password: Option<&str>, sync: Option<&str>) -> StoreConnect {
        self.at(&self.address, password, sync)
    }

    fn at(&self, url: &str, password: Option<&str>, sync: Option<&str>) -> StoreConnect {
        StoreConnect {
            store: StoreName::parse("pg").unwrap(),
            url: url.to_owned(),
            user: Some(self.role.clone()),
            password: password.map(str::to_owned),
            synchronous_commit: sync.map(str::to_owned),
            dry_run: false,
        }
    }

    /// `request` checked and saved, as `store connect` does.
    fn connect(&self, request: &StoreConnect) -> Result<SdkValue, SdkRefusal> {
        let update = prepare(&self.home, request)?.expect("pg is connected");
        update.save(&self.home, request, USED)
    }

    /// The server takes `password` for the role from now on.
    fn password(&self, password: &str) {
        let mut admin = postgres::Client::connect(&self.source, postgres::NoTls).unwrap();
        let sql = format!("ALTER ROLE {} PASSWORD '{password}'", self.role);
        admin.batch_execute(&sql).unwrap();
    }

    fn busy(&self, busy: bool) {
        let marker = self.home.join("busy");
        match busy {
            true => std::fs::write(marker, b"").unwrap(),
            false => std::fs::remove_file(marker).unwrap(),
        }
    }

    fn record(&self) -> StoreRecord {
        StoreRecord::read(&self.home, "pg").unwrap().unwrap()
    }

    fn saved(&self) -> Option<String> {
        let saved = login::read(&self.home, "pg").unwrap();
        saved.map(|saved| saved.password().to_owned())
    }

    /// The server's sessions of the role, by backend pid.
    fn sessions(&self) -> Vec<i32> {
        let mut admin = postgres::Client::connect(&self.source, postgres::NoTls).unwrap();
        let sql = "SELECT pid FROM pg_stat_activity WHERE usename = $1 ORDER BY pid";
        let rows = admin.query(sql, &[&self.role]).unwrap();
        rows.iter().map(|row| row.get(0)).collect()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let record = StoreRecord::read(&self.home, "pg").ok().flatten();
        if let Some(record) = record {
            let _ = close::close(&record.postgresql_key(&self.home, "pg"));
        }
        if let Ok(mut admin) = postgres::Client::connect(&self.source, postgres::NoTls) {
            let database = format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.database);
            let _ = admin.batch_execute(&database);
            let _ = admin.batch_execute(&format!("DROP ROLE IF EXISTS {}", self.role));
        }
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

/// `refusal` is the connect's `InUse`: what uses the Store, the safe way
/// through, and no password.
fn in_use(refusal: SdkRefusal) {
    assert_eq!(refusal.code, "InUse", "{refusal:?}");
    let message = &refusal.message;
    for said in [
        "change only while nothing uses it",
        "has running Sandboxes: s1",
        "set the old one back first on the server itself",
        "commit the changes",
        "layerfs sandbox remove <sandbox>",
        "then change the password on the server and run `layerfs store connect pg <url>",
        "--force` loses uncommitted changes",
    ] {
        assert!(message.contains(said), "{said}: {message}");
    }
    // `store connect` cannot put a password back on the server
    assert!(!message.contains("with the old password"), "{message}");
    for secret in ["one", "two"] {
        assert!(!message.contains(&format!("'{secret}'")), "{message}");
    }
}

#[test]
fn a_change_is_refused_while_the_store_is_used_and_the_same_values_are_let_in() {
    let Some(fixture) = Fixture::new("rule") else {
        return;
    };
    fixture.busy(true);
    let revision = fixture.record().login_revision().map(str::to_owned);
    // the same values, given or kept: let in, nothing written
    for request in [
        fixture.request(None, None),
        fixture.request(Some("one"), Some("local")),
    ] {
        let answer = fixture.connect(&request).unwrap();
        assert_eq!(answer.get_text("outcome"), Some("updated"));
        assert_eq!(fixture.record().login_revision(), revision.as_deref());
    }
    // `synchronous_commit` alone
    in_use(
        fixture
            .connect(&fixture.request(None, Some("on")))
            .unwrap_err(),
    );
    assert_eq!(fixture.record().text("synchronous_commit"), Some("local"));
    // the password, which the server already takes
    fixture.password("two");
    in_use(
        fixture
            .connect(&fixture.request(Some("two"), None))
            .unwrap_err(),
    );
    assert_eq!(fixture.saved().as_deref(), Some("one"));
    // the address
    let other = format!("{}&application_name=other", fixture.address);
    in_use(
        fixture
            .connect(&fixture.at(&other, Some("two"), None))
            .unwrap_err(),
    );
    assert_eq!(fixture.record().text("url"), Some(fixture.address.as_str()));
    assert_eq!(fixture.record().login_revision(), revision.as_deref());
    // nothing uses it: saved, at a new login revision
    fixture.busy(false);
    fixture
        .connect(&fixture.request(Some("two"), None))
        .unwrap();
    assert_eq!(fixture.saved().as_deref(), Some("two"));
    assert_ne!(fixture.record().login_revision(), revision.as_deref());
}

/// A home that holds no password of the Store takes one while the Store is
/// used, its address, user and setting unchanged (`sandbox remove --force`
/// could not close the Store's daemons otherwise); with any of those changed
/// too it is refused as any change is.
#[test]
fn a_home_with_no_saved_password_takes_one_while_the_store_is_used() {
    let Some(fixture) = Fixture::new("fill") else {
        return;
    };
    fixture.busy(true);
    login::forget(&fixture.home, "pg").unwrap();
    let other = format!("{}&application_name=other", fixture.address);
    in_use(
        fixture
            .connect(&fixture.request(Some("one"), Some("on")))
            .unwrap_err(),
    );
    in_use(
        fixture
            .connect(&fixture.at(&other, Some("one"), None))
            .unwrap_err(),
    );
    assert_eq!(fixture.saved(), None);
    fixture
        .connect(&fixture.request(Some("one"), None))
        .unwrap();
    assert_eq!(fixture.saved().as_deref(), Some("one"));
    // once saved, another password is a change again
    fixture.password("two");
    in_use(
        fixture
            .connect(&fixture.request(Some("two"), None))
            .unwrap_err(),
    );
}

/// Two connects checked at once: the second to save finds the saved
/// password, or the record, changed under the locks and is `Conflict`,
/// whatever it gives; what the first saved stays.
#[test]
fn a_connect_saved_over_while_it_was_checked_is_a_conflict() {
    let Some(fixture) = Fixture::new("race") else {
        return;
    };
    let home = &fixture.home;
    fixture.password("two");
    let two = fixture.request(Some("two"), None);
    let late = prepare(home, &two).unwrap().unwrap();
    fixture.password("three");
    let three = fixture.request(Some("three"), None);
    prepare(home, &three)
        .unwrap()
        .unwrap()
        .save(home, &three, USED)
        .unwrap();
    let refusal = late.save(home, &two, USED).unwrap_err();
    assert_eq!(refusal.code, "Conflict", "{refusal:?}");
    assert_eq!(fixture.saved().as_deref(), Some("three"));

    // one that gives no password, its setting alone
    let setting = fixture.request(None, Some("on"));
    let late = prepare(home, &setting).unwrap().unwrap();
    fixture.password("four");
    let four = fixture.request(Some("four"), None);
    prepare(home, &four)
        .unwrap()
        .unwrap()
        .save(home, &four, USED)
        .unwrap();
    let refusal = late.save(home, &setting, USED).unwrap_err();
    assert_eq!(refusal.code, "Conflict", "{refusal:?}");
    assert_eq!(fixture.saved().as_deref(), Some("four"));
    assert_eq!(fixture.record().text("synchronous_commit"), Some("local"));
}

/// A record an earlier build wrote with a `dial_revision` (retired) reads
/// and connects as any other, and keeps the field as it was: a change of
/// the login, which an earlier build gave a new one, leaves it, and a
/// record without one is never given one.
#[test]
fn a_record_with_a_retired_dial_revision_connects_as_any_other() {
    let Some(fixture) = Fixture::new("retired") else {
        return;
    };
    fixture.password("two");
    fixture
        .connect(&fixture.request(Some("two"), None))
        .unwrap();
    assert_eq!(fixture.record().text("dial_revision"), None);
    let old = fixture.record().with("dial_revision", SdkValue::text("r1"));
    old.write(&fixture.home).unwrap();
    fixture.connect(&fixture.request(None, None)).unwrap();
    fixture.connect(&fixture.request(None, Some("on"))).unwrap();
    fixture.password("three");
    let revision = fixture.record().login_revision().map(str::to_owned);
    fixture
        .connect(&fixture.request(Some("three"), None))
        .unwrap();
    let record = fixture.record();
    assert_eq!(record.text("synchronous_commit"), Some("on"));
    assert_ne!(record.login_revision(), revision.as_deref());
    assert_eq!(record.text("dial_revision"), Some("r1"));
}

/// A process that holds the Store open reopens it at the login saved since
/// (another process's `store connect`, which cannot close this one's
/// sessions) before a call reuses it: its sessions of the earlier login go.
#[test]
fn an_open_store_is_reopened_at_a_new_login_before_it_is_reused() {
    let Some(fixture) = Fixture::new("reopen") else {
        return;
    };
    let home: &Path = &fixture.home;
    let args = |record: &StoreRecord| OpenArgs::of_record(home, "pg", record).unwrap();
    let first = fixture.record();
    cache::hold(&args(&first), None).unwrap();
    let before = fixture.sessions();
    assert!(!before.is_empty(), "the open Store holds sessions");
    // the same login: reused as it is
    cache::hold(&args(&first), None).unwrap();
    assert_eq!(fixture.sessions(), before);
    // another process saved a new login
    fixture.password("two");
    login::save(home, "pg", "two").unwrap();
    let saved = first.with_new_login_revision().unwrap();
    saved.write(home).unwrap();
    let now = fixture.record();
    cache::hold(&args(&now), None).unwrap();
    // a closed session's backend leaves the server's list once it exits
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let pause = std::time::Duration::from_millis(20);
    let mut after = fixture.sessions();
    layerfs_os::process::wait_while(deadline, pause, || {
        after = fixture.sessions();
        after.iter().any(|pid| before.contains(pid))
    });
    assert!(!after.is_empty(), "reopened");
    assert!(
        after.iter().all(|pid| !before.contains(pid)),
        "{before:?} -> {after:?}"
    );
}
