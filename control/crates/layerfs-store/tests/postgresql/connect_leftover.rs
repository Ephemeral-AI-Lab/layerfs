//! A new `store.connect` meets what a killed new-Store restore left in
//! `store/<s>/` (layerfs-project#373 B2): project records written before
//! the Store record (B10), a Store file linked from the ended restore's
//! folder, and no Store record. Under the home lock, before it writes the
//! record, the connect sweeps ended restore folders as `store.create`
//! does, so the connected Store takes none of those records over and the
//! linked file goes; project records that no restore folder proves its own
//! refuse `Exists`, and nothing is recorded or saved.
//!
//! Needs a writable PostgreSQL server: set `LAYERFS_TEST_POSTGRES_URL` to a
//! libpq connection string or URL. The test creates and drops its own
//! databases. Without the variable it reports NOT_RUN.
use layerfs_home::disk::paths;
use layerfs_home::names::StoreName;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store::admin::record::store::{StoreKind, StoreRecord};
use layerfs_store::backend::postgresql::connect::{connect, StoreConnect};
use layerfs_store::backend::postgresql::login;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::server::{self, database_url};

static NEXT: AtomicU64 = AtomicU64::new(0);

fn unique(tag: &str) -> String {
    format!(
        "lfs_connect_left_{tag}_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// An empty database of its own and a new home with no Store in it.
struct Fixture {
    source: String,
    database: String,
    url: String,
    home: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Option<Self> {
        let Ok(source) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
            crate::not_run::not_run("LAYERFS_TEST_POSTGRES_URL is unset");
            return None;
        };
        let database = unique(tag);
        let mut admin = postgres::Client::connect(&source, postgres::NoTls).unwrap();
        admin
            .batch_execute(&format!("CREATE DATABASE {database}"))
            .unwrap();
        let url = database_url(&source, &database);
        let home = std::env::temp_dir().join(unique(&format!("home_{tag}")));
        let _ = std::fs::remove_dir_all(&home);
        layerfs_home::disk::layout::create(&home).unwrap();
        Some(Self {
            source,
            database,
            url,
            home,
        })
    }

    /// The first connect of Store `pg` to this fixture's database.
    fn connect(&self) -> Result<SdkValue, SdkRefusal> {
        let login = server::login(&self.url);
        let request = StoreConnect {
            store: StoreName::parse("pg").unwrap(),
            url: login.address,
            user: Some(login.user),
            password: Some(login.password),
            synchronous_commit: None,
            dry_run: false,
        };
        connect(&self.home, &request)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Ok(mut admin) = postgres::Client::connect(&self.source, postgres::NoTls) {
            let _ = admin.batch_execute(&format!(
                "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                self.database
            ));
        }
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

/// What a new-Store restore of `pg` killed after its project records
/// leaves: `store/pg/project/p/record.json` and, when `linked`, the ended
/// restore's folder `store/.restore-killed/` (its `lock` free) with the
/// download that `store/pg/store.sqlite` is a hard link to. The restore
/// folder it answers.
fn orphan(home: &Path, linked: bool) -> PathBuf {
    let record = paths::project_record(home, "pg", "p");
    std::fs::create_dir_all(record.parent().unwrap()).unwrap();
    std::fs::write(&record, br#"{"name":"p"}"#).unwrap();
    let restore = home.join("store").join(".restore-killed");
    if linked {
        std::fs::create_dir_all(&restore).unwrap();
        std::fs::write(restore.join("lock"), b"").unwrap();
        std::fs::write(restore.join("store.sqlite"), b"a downloaded Store").unwrap();
        std::fs::hard_link(restore.join("store.sqlite"), paths::store_file(home, "pg")).unwrap();
    }
    restore
}

#[test]
fn a_connect_takes_no_project_record_over_from_a_killed_restore() {
    let Some(fixture) = Fixture::new("swept") else {
        return;
    };
    let home = &fixture.home;
    let restore = orphan(home, true);
    std::fs::write(restore.join("store-name"), b"pg").unwrap();
    let answer = fixture.connect().unwrap();
    assert_eq!(answer.get_text("outcome"), Some("connected"), "{answer:?}");
    let record = StoreRecord::read(home, "pg")
        .unwrap()
        .expect("pg is recorded");
    assert_eq!(record.kind().unwrap(), StoreKind::Postgresql);
    assert!(
        !paths::project_dir(home, "pg", "p").exists(),
        "the connected Store took the killed restore's project record p over"
    );
    assert!(
        !paths::store_file(home, "pg").exists(),
        "the killed restore's Store file stays in the PostgreSQL Store's folder"
    );
    assert!(!restore.exists(), "the ended restore folder stays");
}

#[test]
fn a_link_without_the_restore_store_name_cannot_authorize_cleanup() {
    let Some(fixture) = Fixture::new("unnamed") else {
        return;
    };
    let home = &fixture.home;
    let restore = orphan(home, true);
    assert_eq!(fixture.connect().unwrap_err().code, "Exists");
    assert!(StoreRecord::read(home, "pg").unwrap().is_none());
    assert!(paths::project_record(home, "pg", "p").is_file());
    assert!(paths::store_file(home, "pg").is_file());
    assert!(restore.join("store.sqlite").is_file());
}

#[test]
fn a_connect_refuses_project_records_no_store_record_names() {
    let Some(fixture) = Fixture::new("refused") else {
        return;
    };
    let home = &fixture.home;
    orphan(home, false);
    let refusal = fixture.connect().unwrap_err();
    assert_eq!(refusal.code, "Exists", "{}", refusal.message);
    let folder = paths::store_dir(home, "pg");
    assert!(
        refusal.message.contains(&folder.display().to_string()),
        "{}",
        refusal.message
    );
    assert!(refusal.message.contains("(p)"), "{}", refusal.message);
    assert!(!paths::store_record(home, "pg").exists(), "pg was recorded");
    assert!(
        login::read(home, "pg").unwrap().is_none(),
        "pg's password was saved"
    );
    assert!(
        paths::project_record(home, "pg", "p").exists(),
        "a record no restore folder proves is never deleted"
    );
}

/// Ephemeral-AI-Lab/layerfs#1277: a connect of a connected Store that changes
/// what is dialled gives its record a new `dial_revision`; one that repeats
/// it, or changes `synchronous_commit` alone, keeps the one it has (none at
/// first).
#[test]
fn only_a_changed_address_or_login_gives_a_new_dial_revision() {
    let Some(fixture) = Fixture::new("dial") else {
        return;
    };
    fixture.connect().unwrap();
    let home = &fixture.home;
    let address = server::login(&fixture.url).address;
    let again = |url: &str, synchronous_commit: Option<&str>| {
        let request = StoreConnect {
            store: StoreName::parse("pg").unwrap(),
            url: url.to_owned(),
            user: None,
            password: None,
            synchronous_commit: synchronous_commit.map(str::to_owned),
            dry_run: false,
        };
        let update = layerfs_store::backend::postgresql::connect::prepare(home, &request);
        let update = update.unwrap().expect("pg is connected");
        update.save(home, &request).unwrap();
        let record = StoreRecord::read(home, "pg").unwrap().unwrap();
        record.dial_revision().map(str::to_owned)
    };
    assert_eq!(again(&address, None), None);
    assert_eq!(again(&address, Some("local")), None);
    let query = if address.contains('?') { '&' } else { '?' };
    let other = format!("{address}{query}application_name=other");
    let first = again(&other, None).expect("another address is dialled");
    assert_eq!(again(&other, None), Some(first.clone()));
    let second = again(&address, None).expect("and the first one again");
    assert_ne!(second, first);

    // one that repeats what it read is saved over others saved meanwhile:
    // daemons may have been started with theirs
    let request = StoreConnect {
        store: StoreName::parse("pg").unwrap(),
        url: address.clone(),
        user: None,
        password: None,
        synchronous_commit: None,
        dry_run: false,
    };
    let late = layerfs_store::backend::postgresql::connect::prepare(home, &request)
        .unwrap()
        .expect("pg is connected");
    again(&other, None).unwrap();
    let third = again(&address, None).unwrap();
    late.save(home, &request).unwrap();
    let record = StoreRecord::read(home, "pg").unwrap().unwrap();
    assert_ne!(record.dial_revision(), Some(third.as_str()));
}

/// A change of the password alone is a new login too: nothing in the record
/// itself differs, and no other connect came between.
#[test]
fn a_changed_password_alone_gives_a_new_dial_revision() {
    let Some(fixture) = Fixture::new("password") else {
        return;
    };
    let (role, home) = (format!("{}_r", fixture.database), &fixture.home);
    let mut admin = postgres::Client::connect(&fixture.source, postgres::NoTls).unwrap();
    let mut password = |verb: &str, password: &str| {
        let sql = format!("{verb} ROLE {role} SUPERUSER LOGIN PASSWORD '{password}'");
        admin.batch_execute(&sql).unwrap();
    };
    let connect = |password: Option<&str>| {
        let request = StoreConnect {
            store: StoreName::parse("pg").unwrap(),
            url: server::login(&fixture.url).address,
            user: Some(role.clone()),
            password: password.map(str::to_owned),
            synchronous_commit: None,
            dry_run: false,
        };
        let prepare = layerfs_store::backend::postgresql::connect::prepare;
        match prepare(home, &request).unwrap() {
            Some(update) => update.save(home, &request).unwrap(),
            None => connect(home, &request).unwrap(),
        };
        let record = StoreRecord::read(home, "pg").unwrap().unwrap();
        record.dial_revision().map(str::to_owned)
    };
    password("CREATE", "only-this-test-s-1");
    assert_eq!(connect(Some("only-this-test-s-1")), None);
    password("ALTER", "only-this-test-s-2");
    let changed = connect(Some("only-this-test-s-2"));
    let kept = [connect(Some("only-this-test-s-2")), connect(None)];
    drop(fixture);
    admin.batch_execute(&format!("DROP ROLE {role}")).unwrap();
    assert!(changed.is_some(), "another password is dialled");
    assert_eq!(kept, [changed.clone(), changed]);
}
