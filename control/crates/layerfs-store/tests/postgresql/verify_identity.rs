//! `store verify` on a PostgreSQL Store tells another Store's identity from
//! a Store of its own whose schema fails validation (layerfs-project#285):
//! the first is refused at admission with no schema Fail, the second is an
//! admission Fail.
//!
//! Needs a writable PostgreSQL server: set `LAYERFS_TEST_POSTGRES_URL` to a
//! libpq connection string or URL. The test creates and drops its own
//! databases. Without the variable it reports NOT_RUN.
use layerfs_history::HistoryCatalogConfig;
use layerfs_home::disk;
use layerfs_persistence::diagnostic::{Observation, Options, Outcome};
use layerfs_persistence::{PostgresHandles, PostgresSelection};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_storage::StoragePolicy;
use layerfs_store::admin::record::identity::{identity_in, Identity};
use layerfs_store::admin::record::store::StoreRecord;
use layerfs_store::backend::postgresql::diagnostic;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

const BINDING: &[u8] = b"verify-identity-postgresql";

static NEXT: AtomicU64 = AtomicU64::new(0);

fn unique(tag: &str) -> String {
    format!(
        "lfs_verify_id_{tag}_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// The URL of `database` on the same server as `source`.
fn database_url(source: &str, database: &str) -> String {
    if source.starts_with("postgres://") || source.starts_with("postgresql://") {
        let (base, query) = match source.split_once('?') {
            Some((base, query)) => (base, format!("?{query}")),
            None => (source, String::new()),
        };
        let scheme = base.find("://").expect("a PostgreSQL URL") + 3;
        match base[scheme..].find('/').map(|at| scheme + at) {
            Some(at) => format!("{}/{database}{query}", &base[..at]),
            None => format!("{base}/{database}{query}"),
        }
    } else {
        format!("{source} dbname={database}")
    }
}

/// A PostgreSQL Store `pgs` in its own database, recorded in its own home.
struct Fixture {
    source: String,
    database: String,
    url: String,
    home: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Option<Self> {
        let Ok(source) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
            eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
            return None;
        };
        let database = unique(tag);
        let mut admin = postgres::Client::connect(&source, postgres::NoTls).unwrap();
        admin
            .batch_execute(&format!("CREATE DATABASE {database}"))
            .unwrap();
        let url = database_url(&source, &database);
        drop(
            PostgresHandles::create(
                &PostgresSelection::new(&url, "layerfs"),
                StoragePolicy::frozen_default(),
                &HistoryCatalogConfig {
                    binding_key: BINDING.to_vec(),
                    cursor_key: [71; 32],
                    incarnation: 7,
                },
            )
            .unwrap(),
        );
        let home = std::env::temp_dir().join(unique(&format!("home_{tag}")));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        disk::ensure(&home).unwrap();
        // `store.connect`'s record shape: the address alone, the user in the
        // record, the password saved under the Store's name (a trust-auth
        // server takes any password).
        let read: postgres::Config = url.parse().expect("LAYERFS_TEST_POSTGRES_URL parses");
        let user = read.get_user().unwrap_or("postgres");
        let password = read.get_password().map_or("unused".to_owned(), |password| {
            String::from_utf8(password.to_vec()).expect("a UTF-8 password")
        });
        layerfs_store::backend::postgresql::login::save(&home, "pgs", &password).unwrap();
        // The address as a URL whichever form the variable takes (CI and the
        // lab give libpq keywords), without its login.
        let host = match read.get_hosts().first() {
            Some(postgres::config::Host::Tcp(host)) => host.clone(),
            other => panic!("a TCP PostgreSQL server: {other:?}"),
        };
        let port = read.get_ports().first().copied().unwrap_or(5432);
        let address = format!("postgresql://{host}:{port}/{database}?sslmode=disable");
        StoreRecord::connected("pgs", &address, user, "layerfs", "local")
            .with("binding", SdkValue::Bytes(BINDING.to_vec()))
            .with("cursor", SdkValue::Bytes(vec![71; 32]))
            .write(&home)
            .unwrap();
        Some(Self {
            source,
            database,
            url,
            home,
        })
    }

    fn record(&self) -> StoreRecord {
        StoreRecord::read(&self.home, "pgs").unwrap().unwrap()
    }

    fn verify(&self, identity: &Identity) -> (Result<bool, SdkRefusal>, Vec<Observation>) {
        let mut observations = Vec::new();
        let result = diagnostic::verify(
            &self.record(),
            identity,
            None,
            Options::default(),
            &mut |o| observations.push(o),
        );
        (result, observations)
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

#[test]
fn another_stores_identity_is_refused_at_admission_without_a_schema_failure() {
    let Some(fixture) = Fixture::new("other") else {
        return;
    };
    let mut identity = identity_in(&fixture.record()).unwrap();
    identity.binding = b"another-store".to_vec();
    let (result, observations) = fixture.verify(&identity);
    let refusal = result.expect_err("another Store's database is refused");
    assert!(
        refusal.message.contains("admission did not pass"),
        "{refusal:?}"
    );
    assert!(
        observations
            .iter()
            .any(|o| o.id == "store.connection.identity" && o.outcome == Outcome::Fail),
        "{observations:?}"
    );
    assert!(
        !observations
            .iter()
            .any(|o| o.id == "store.schema.admission"),
        "{observations:?}"
    );
}

#[test]
fn matching_identity_with_a_failing_schema_is_an_admission_failure() {
    let Some(fixture) = Fixture::new("schema") else {
        return;
    };
    let mut store = postgres::Client::connect(&fixture.url, postgres::NoTls).unwrap();
    store
        .batch_execute("UPDATE layerfs.history_meta SET schema_definition=schema_definition||' '")
        .unwrap();
    drop(store);
    let identity = identity_in(&fixture.record()).unwrap();
    let (result, observations) = fixture.verify(&identity);
    assert!(result.is_err(), "{observations:?}");
    assert!(
        observations
            .iter()
            .any(|o| o.id == "store.connection.identity" && o.outcome == Outcome::Pass),
        "{observations:?}"
    );
    assert!(
        observations
            .iter()
            .any(|o| o.id == "store.schema.admission" && o.outcome == Outcome::Fail),
        "{observations:?}"
    );
}
