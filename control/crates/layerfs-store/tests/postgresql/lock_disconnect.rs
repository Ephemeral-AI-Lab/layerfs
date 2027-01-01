//! PostgreSQL `store.disconnect` ordered X-covered local directory drain
//! (SQLite lock residue cleanup, symlink never followed) and SQLite -> PG ->
//! disconnect -> SQLite same-name lifecycle.
#![cfg(target_os = "linux")]

use layerfs_home::disk::{layout, paths};
use layerfs_home::names::StoreName;
use layerfs_persistence::{Lifetime, SqliteHandles};
use layerfs_store::backend::postgresql::connect::{connect, disconnect, StoreConnect};
use layerfs_store::backend::sqlite::create::create;
use layerfs_store::backend::sqlite::remove::remove;
use layerfs_store::LEASES;
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use super::server::{database_url, login};

static NEXT: AtomicU64 = AtomicU64::new(0);

fn unique(tag: &str) -> String {
    format!(
        "lfs471disc_{tag}_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

fn connect_req(name: &str, url: &str, user: &str, password: &str) -> StoreConnect {
    StoreConnect {
        store: StoreName::parse(name).unwrap(),
        url: url.to_owned(),
        user: Some(user.to_owned()),
        password: Some(password.to_owned()),
        synchronous_commit: None,
        dry_run: false,
    }
}

struct PgFixture {
    source: String,
    database: String,
    url: String,
    home: PathBuf,
    user: String,
    password: String,
}

impl PgFixture {
    fn new(tag: &str) -> Option<Self> {
        let Ok(source) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
            crate::not_run::not_run("LAYERFS_TEST_POSTGRES_URL is unset");
            return None;
        };
        let database = unique(tag);
        let mut admin = postgres::Client::connect(&source, postgres::NoTls)
            .expect("LAYERFS_TEST_POSTGRES_URL is set but admin connect failed");
        admin
            .batch_execute(&format!("CREATE DATABASE {database}"))
            .unwrap();
        let source_url = database_url(&source, &database);
        let cred = login(&source_url);
        let url = cred.address.clone();
        let home = std::env::temp_dir().join(unique(&format!("home_{tag}")));
        let _ = fs::remove_dir_all(&home);
        layout::create(&home).unwrap();
        Some(Self {
            source,
            database,
            url,
            home,
            user: cred.user,
            password: cred.password,
        })
    }
}

impl Drop for PgFixture {
    fn drop(&mut self) {
        if let Ok(mut admin) = postgres::Client::connect(&self.source, postgres::NoTls) {
            let _ = admin.batch_execute(&format!(
                "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                self.database
            ));
        }
        let _ = fs::remove_dir_all(&self.home);
    }
}

#[test]
fn pg_disconnect_drains_sqlite_residue_and_same_name_cycles() {
    let Some(f) = PgFixture::new("cycle") else {
        return;
    };
    let url = f.url.clone();
    let user = f.user.clone();
    let password = f.password.clone();
    let home = f.home.clone();

    // 1. Create and remove a SQLite Store named `shop` -> connect PG as `shop`.
    create(&home, &StoreName::parse("shop").unwrap(), None).unwrap();
    let sqlite_file = paths::store_file(&home, "shop");
    assert!(sqlite_file.is_file());
    remove(&home, "shop", LEASES).unwrap();
    assert!(!paths::store_dir(&home, "shop").exists());

    let pg_name = StoreName::parse("shop").unwrap();
    connect(&home, &connect_req("shop", &url, &user, &password)).expect("connect PG Store shop");

    // Plant SQLite lock residue and an extra SQLite file inside the PG Store's local folder.
    let dir = paths::store_dir(&home, "shop");
    let residue_db = dir.join("store.sqlite");
    drop(
        SqliteHandles::create(
            layerfs_persistence::PersistenceConfig::sqlite(&residue_db)
                .with_sqlite_profile(layerfs_persistence::SqlitePersistenceProfile::Normal),
            layerfs_storage::StoragePolicy::frozen_default(),
            &layerfs_history::HistoryCatalogConfig {
                binding_key: b"pg-disconnect-residue".to_vec(),
                cursor_key: [81; 32],
                incarnation: 1,
            },
        )
        .unwrap()
        .seal()
        .unwrap(),
    );
    let s = Lifetime::store_shared(&residue_db).unwrap();
    drop(s.project(&[0x31; 17], true).unwrap());
    drop(s.branch(&[0x11; 17], true).unwrap());
    drop(s);
    assert!(Lifetime::store_shared(&residue_db).is_ok());
    // Drop `s` earlier kept .lock; create extra orphan child lock files.
    fs::write(
        dir.join("store.sqlite.project-31ffffffffffffffffffffffffffffffff.lock"),
        b"",
    )
    .unwrap();

    disconnect(&home, &pg_name, LEASES)
        .expect("disconnect with SQLite lock residue drains cleanly");
    assert!(
        !dir.exists(),
        "PG local folder fully removed with no ENOTEMPTY"
    );
    let users_lock = home.join("store").join(".shop.users.lock");
    assert!(
        users_lock.is_file(),
        ".shop.users.lock preserved outside folder"
    );

    // Reconnect PG Store of same name to same DB -> PG data/server side intact -> disconnect again.
    connect(&home, &connect_req("shop", &url, &user, &password))
        .expect("reconnect PG proves server data kept");
    disconnect(&home, &pg_name, LEASES).unwrap();

    // Now same name `shop` as a fresh SQLite Store again.
    create(&home, &StoreName::parse("shop").unwrap(), None).unwrap();
    assert!(layerfs_persistence::read_heads(&paths::store_file(&home, "shop")).is_ok());
    remove(&home, "shop", LEASES).unwrap();
}

#[test]
fn pg_disconnect_symlink_store_dir_never_followed() {
    let Some(f) = PgFixture::new("sym") else {
        return;
    };
    let url = f.url.clone();
    let user = f.user.clone();
    let password = f.password.clone();
    let home = f.home.clone();
    let name = StoreName::parse("symstore").unwrap();
    connect(&home, &connect_req("symstore", &url, &user, &password)).unwrap();

    // Move the real Store folder to an external target and link `store/symstore` -> target.
    let store_dir = paths::store_dir(&home, "symstore");
    let target_dir = home.join("external-sym-target");
    fs::rename(&store_dir, &target_dir).unwrap();
    let sentinel = target_dir.join("sentinel-keep.txt");
    fs::write(&sentinel, b"never follow me").unwrap();
    std::os::unix::fs::symlink(&target_dir, &store_dir).unwrap();

    disconnect(&home, &name, LEASES).expect("disconnect removes symlink itself");
    assert!(
        fs::symlink_metadata(&store_dir).is_err(),
        "symlink itself unlinked"
    );
    assert!(target_dir.is_dir(), "target directory never removed");
    assert_eq!(
        fs::read(&sentinel).unwrap(),
        b"never follow me",
        "target file content untouched"
    );
    assert!(
        target_dir.join("record.json").is_file(),
        "target record.json never touched"
    );
}
