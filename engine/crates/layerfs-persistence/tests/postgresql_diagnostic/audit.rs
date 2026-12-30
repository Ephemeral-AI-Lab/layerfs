//! Real PostgreSQL audits.
use layerfs_content::{encode_whole_file_payload, FinalizedObject, ObjectRole};
use layerfs_history::HistoryCatalogConfig;
use layerfs_persistence::{
    diagnostic::{self, Options, Outcome},
    PostgresHandles, PostgresSelection,
};
use layerfs_storage::{Storage, StoragePolicy};
use std::time::{Duration, Instant};

use crate::pg_doctor::conninfo;

#[test]
fn deadline_driver_reads_one_view_and_ordinary_sync_writes_still_work() {
    let Ok(url) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return;
    };
    let schema = format!("doctor_audit_{}", std::process::id());
    let selection = PostgresSelection::new(&url, &schema);
    let authority = HistoryCatalogConfig {
        binding_key: b"doctor-pg-fixture".to_vec(),
        cursor_key: [71; 32],
        incarnation: 7,
    };
    let writer =
        PostgresHandles::create(&selection, StoragePolicy::frozen_default(), &authority).unwrap();
    let put = |text: &[u8]| {
        let storage = Storage::new(writer.storage.clone()).unwrap();
        let save = storage.begin_save().unwrap();
        save.accept(
            FinalizedObject::new(
                ObjectRole::WholeFile,
                encode_whole_file_payload(text).unwrap(),
            )
            .unwrap(),
        )
        .unwrap();
        save.finish().unwrap();
    };
    put(b"original PostgreSQL saved payload");
    let mut mutation = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    // Bypass immutable-row triggers only on the disposable test connection.
    mutation
        .batch_execute("SET session_replication_role=replica")
        .unwrap();
    let (pack, digest): (i64, Vec<u8>) = {
        let row = mutation
            .query_one(&format!("SELECT pack_id,digest FROM {schema}.pack"), &[])
            .unwrap();
        (row.get(0), row.get(1))
    };
    let mut damaged = digest.clone();
    damaged[0] ^= 1;
    let update = format!("UPDATE {schema}.pack SET digest=$2 WHERE pack_id=$1");
    let deadline = Instant::now() + Duration::from_secs(10);
    let reader = PostgresHandles::open_diagnostic(
        &selection,
        &authority.binding_key,
        authority.cursor_key,
        Some(deadline),
        &mut fixture_resolver,
    )
    .unwrap();
    let before = reader.diagnostics().unwrap();
    let mut observations = Vec::new();
    reader
        .diagnose(
            Options {
                deadline: Some(deadline),
                ..Options::default()
            },
            &mut |o| {
                if o.id == "store.snapshot" {
                    put(b"published after diagnostic snapshot");
                    // Readers that begin their own snapshot would see and
                    // reject the corrupt body for the already-indexed pack.
                    assert_eq!(mutation.execute(&update, &[&pack, &damaged]).unwrap(), 1);
                }
                observations.push(o);
            },
        )
        .unwrap();
    assert!(
        !observations.iter().any(|o| o.outcome == Outcome::Fail),
        "{observations:?}"
    );
    assert!(
        observations
            .iter()
            .any(|o| o.id == "store.objects.summary" && o.message.starts_with("1 winning")),
        "{observations:?}"
    );
    if std::env::var_os("LAYERFS_TEST_EXPECT_AMCHECK").is_some() {
        assert!(
            observations
                .iter()
                .any(|o| o.id == "store.database.relations.summary" && o.outcome == Outcome::Pass),
            "{observations:?}"
        );
    }
    let after = reader.diagnostics().unwrap();
    assert_eq!(after.write_transactions, before.write_transactions);
    assert_eq!(after.write_commits, before.write_commits);
    drop(reader);
    assert_eq!(mutation.execute(&update, &[&pack, &digest]).unwrap(), 1);
    put(b"ordinary synchronous writer after diagnostics");
    // A duplicate physical locator's invalid record position must reach the
    // content checks even when it has the same pack and object ID.
    mutation
        .batch_execute(&format!("DROP INDEX {schema}.object_location_object_id"))
        .unwrap();
    let duplicate = format!(
        "INSERT INTO {schema}.object_location(pack_id,canonical_length,role,group_number,record_number,object_id,ancestors)
         SELECT pack_id,canonical_length,role,group_number,record_number+(copies.n=4096)::integer,object_id,ancestors
         FROM {schema}.object_location CROSS JOIN generate_series(1,4096) copies(n) WHERE pack_id=$1"
    );
    assert_eq!(mutation.execute(&duplicate, &[&pack]).unwrap(), 4096);
    let duplicate_view = PostgresHandles::open_diagnostic(
        &selection,
        &authority.binding_key,
        authority.cursor_key,
        None,
        &mut fixture_resolver,
    )
    .unwrap();
    let mut duplicate_observations = Vec::new();
    duplicate_view
        .diagnose(Options::default(), &mut |observation| {
            duplicate_observations.push(observation)
        })
        .unwrap();
    assert!(
        duplicate_observations
            .iter()
            .any(|o| o.id == "store.objects"
                && o.outcome == Outcome::Fail
                && o.message.contains("duplicate object locator")),
        "{duplicate_observations:?}"
    );
    assert!(
        duplicate_observations
            .iter()
            .any(|o| o.id == "store.objects.summary" && o.message.starts_with("4099 winning")),
        "{duplicate_observations:?}"
    );
    drop(duplicate_view);
    let mut connection = Vec::new();
    diagnostic::postgresql_connection(
        &selection,
        b"doctor-pg-fixture",
        Options {
            deadline: Some(Instant::now() + Duration::from_secs(3)),
            ..Options::default()
        },
        &mut fixture_resolver,
        &mut |o| connection.push(o),
    )
    .unwrap();
    assert!(
        connection
            .iter()
            .any(|o| o.id == "store.connection.authentication" && o.outcome == Outcome::Pass),
        "{connection:?}"
    );
    drop(writer);
    let fallback_url = conninfo::with_failing_first_host(&url);
    assert_ne!(
        fallback_url, url,
        "failover fixture must actually rewrite the conninfo host"
    );
    let fallback = PostgresSelection::new(&fallback_url, &schema);
    let mut attempted = Vec::new();
    let mut recording = |host: &str, port: u16, until: Instant| {
        attempted.push((host.to_owned(), port));
        fixture_resolver(host, port, until)
    };
    let mut fallback_observations = Vec::new();
    diagnostic::postgresql_connection(
        &fallback,
        &authority.binding_key,
        Options {
            deadline: Some(Instant::now() + Duration::from_secs(3)),
            ..Options::default()
        },
        &mut recording,
        &mut |o| fallback_observations.push(o),
    )
    .unwrap();
    assert!(
        attempted.iter().any(|(host, _)| host == "missing.invalid"),
        "failover case must first attempt the unresolvable host: {attempted:?}"
    );
    assert!(
        fallback_observations
            .iter()
            .any(|o| o.id == "store.connection.identity" && o.outcome == Outcome::Pass),
        "{fallback_observations:?}"
    );
    let mut client = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    client
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .unwrap();
}

#[test]
fn lock_wait_cancellation_releases_backend_work_and_snapshot() {
    let Ok(url) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return;
    };
    let schema = format!("doctor_cancel_{}", std::process::id());
    let application = format!("doctor_cancel_{}", std::process::id());
    // The connection string is not reserialized or logged; an explicit startup
    // option marks the diagnostic session for independent backend observation.
    let diagnostic_url = conninfo::with_option(&url, "application_name", &application);
    let selection = PostgresSelection::new(&diagnostic_url, &schema);
    let authority = HistoryCatalogConfig {
        binding_key: b"doctor-pg-cancel".to_vec(),
        cursor_key: [71; 32],
        incarnation: 7,
    };
    let writer =
        PostgresHandles::create(&selection, StoragePolicy::frozen_default(), &authority).unwrap();
    let reader = PostgresHandles::open_diagnostic(
        &selection,
        &authority.binding_key,
        authority.cursor_key,
        None,
        &mut fixture_resolver,
    )
    .unwrap();
    let mut lock = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    lock.batch_execute(&format!(
        "BEGIN; LOCK TABLE {schema}.object_location IN ACCESS EXCLUSIVE MODE"
    ))
    .unwrap();
    let mut observations = Vec::new();
    // Only the wait for the lock runs against the deadline, not the setup.
    let started = Instant::now();
    let deadline = started + Duration::from_millis(250);
    assert!(reader
        .diagnose(
            Options {
                deadline: Some(deadline),
                ..Options::default()
            },
            &mut |o| observations.push(o)
        )
        .is_err());
    assert!(started.elapsed() < Duration::from_millis(1500));
    let mut monitor = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    let count:i64=monitor.query_one("SELECT count(*) FROM pg_stat_activity WHERE application_name=$1 AND (state LIKE 'idle in transaction%' OR (state='active' AND wait_event_type='Lock'))",&[&application]).unwrap().get(0);
    assert_eq!(
        count, 0,
        "backend work/snapshot must be released; {observations:?}"
    );
    drop(reader);
    lock.batch_execute("ROLLBACK").unwrap();
    drop(writer);
    monitor
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .unwrap();
}

#[test]
fn cancellation_signal_without_deadline_releases_backend_work_and_snapshot() {
    let Ok(url) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return;
    };
    let schema = format!("doctor_signal_{}", std::process::id());
    let application = format!("doctor_signal_{}", std::process::id());
    // The connection string is not reserialized or logged; an explicit startup
    // option marks the diagnostic session for independent backend observation.
    let diagnostic_url = conninfo::with_option(&url, "application_name", &application);
    let selection = PostgresSelection::new(&diagnostic_url, &schema);
    let authority = HistoryCatalogConfig {
        binding_key: b"doctor-pg-cancel".to_vec(),
        cursor_key: [71; 32],
        incarnation: 7,
    };
    let writer =
        PostgresHandles::create(&selection, StoragePolicy::frozen_default(), &authority).unwrap();
    let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reader = PostgresHandles::open_diagnostic(
        &selection,
        &authority.binding_key,
        authority.cursor_key,
        None,
        &mut fixture_resolver,
    )
    .unwrap();
    let mut lock = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    lock.batch_execute(&format!(
        "BEGIN; LOCK TABLE {schema}.object_location IN ACCESS EXCLUSIVE MODE"
    ))
    .unwrap();
    let signal = cancelled.clone();
    let mut monitor = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    monitor
        .batch_execute("SET statement_timeout = '1s'")
        .unwrap();
    // A failed monitor must also release the diagnostic waiting on our lock.
    struct SignalOnDrop<'a>(&'a std::sync::atomic::AtomicBool);
    impl Drop for SignalOnDrop<'_> {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
    let app = application.clone();
    let signaller = std::thread::spawn(move || {
        let notify = SignalOnDrop(&signal);
        // Wait until this backend is blocked in SQL. Always unblock the test
        // even if the expected query fails to appear.
        let until = Instant::now() + Duration::from_secs(5);
        let blocked = loop {
            let waiting: bool = monitor
                .query_one(
                    "SELECT EXISTS(SELECT FROM pg_catalog.pg_stat_activity
                     WHERE application_name=$1 AND wait_event_type='Lock')",
                    &[&app],
                )
                .unwrap()
                .get(0);
            if waiting || Instant::now() >= until {
                break waiting;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        drop(notify);
        assert!(blocked, "diagnostic did not reach the locked relation");
        monitor
    });
    let mut observations = Vec::new();
    let started = Instant::now();
    assert!(reader
        .diagnose(
            Options {
                deadline: None,
                cancelled: Some(&cancelled),
                ..Options::default()
            },
            &mut |o| observations.push(o)
        )
        .is_err());
    let mut monitor = signaller.join().unwrap();
    assert!(
        observations
            .iter()
            .any(|o| o.id == "store.cancellation.release" && o.outcome == Outcome::Pass),
        "{observations:?}"
    );
    assert!(started.elapsed() < Duration::from_millis(1500));
    let count:i64=monitor.query_one("SELECT count(*) FROM pg_catalog.pg_stat_activity WHERE application_name=$1 AND (state LIKE 'idle in transaction%' OR (state='active' AND wait_event_type='Lock'))",&[&application]).unwrap().get(0);
    assert_eq!(
        count, 0,
        "backend work/snapshot must be released; {observations:?}"
    );
    lock.batch_execute("ROLLBACK").unwrap();
    // A delayed CancelRequest on another socket could still reach this
    // backend. Snapshot release alone cannot authorize its reuse.
    assert_eq!(
        reader.diagnose(Options::default(), &mut |_| {}),
        Err(layerfs_storage::port::PersistenceError::Uncertain)
    );
    drop(reader);
    let reader = PostgresHandles::open_diagnostic(
        &selection,
        &authority.binding_key,
        authority.cursor_key,
        None,
        &mut fixture_resolver,
    )
    .unwrap();
    let fresh = std::sync::atomic::AtomicBool::new(false);
    let check = |flag| {
        reader.diagnose(
            Options {
                quick: true,
                cancelled: flag,
                ..Options::default()
            },
            &mut |_| {},
        )
    };
    // A stop already set at the next call cannot send a cancel against
    // unrelated work. The same handle must accept a fresh or absent flag.
    let before = reader.diagnostics().unwrap().round_trips;
    assert!(check(Some(&*cancelled)).is_err());
    assert_eq!(reader.diagnostics().unwrap().round_trips, before);
    check(Some(&fresh)).unwrap();
    check(None).unwrap();
    drop(reader);
    drop(writer);
    monitor
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .unwrap();
}

fn fixture_resolver(
    host: &str,
    port: u16,
    _deadline: Instant,
) -> std::io::Result<Vec<std::net::SocketAddr>> {
    host.parse::<std::net::IpAddr>()
        .map(|ip| vec![std::net::SocketAddr::new(ip, port)])
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "fixture accepts numeric hosts only",
            )
        })
}

#[test]
fn denied_signature_read_is_unknown_instead_of_corruption() {
    let Ok(url) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
        return;
    };
    let schema = format!("doctor_denied_{}", std::process::id());
    let role = format!("doctor_denied_{}", std::process::id());
    let selection = PostgresSelection::new(&url, &schema);
    let authority = HistoryCatalogConfig {
        binding_key: b"doctor-denied".to_vec(),
        cursor_key: [71; 32],
        incarnation: 7,
    };
    let writer =
        PostgresHandles::create(&selection, StoragePolicy::frozen_default(), &authority).unwrap();
    let mut admin = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    admin.batch_execute(&format!("CREATE ROLE {role}; GRANT USAGE ON SCHEMA {schema} TO {role}; GRANT SELECT ON ALL TABLES IN SCHEMA {schema} TO {role}")).unwrap();
    let restricted_url = conninfo::with_option(&url, "options", &format!("-c role={role}"));
    let restricted = PostgresSelection::new(&restricted_url, &schema);
    let reader = PostgresHandles::open_diagnostic(
        &restricted,
        &authority.binding_key,
        authority.cursor_key,
        Some(Instant::now() + Duration::from_secs(3)),
        &mut fixture_resolver,
    )
    .unwrap();
    admin
        .batch_execute(&format!(
            "REVOKE SELECT ON {schema}.content_signature FROM {role}"
        ))
        .unwrap();
    let mut observations = Vec::new();
    let _ = reader.diagnose(
        Options {
            quick: true,
            deadline: Some(Instant::now() + Duration::from_secs(2)),
            cancelled: None,
        },
        &mut |o| observations.push(o),
    );
    assert!(
        observations
            .iter()
            .any(|o| o.id == "store.advisory.signatures" && o.outcome == Outcome::Unknown),
        "{observations:?}"
    );
    assert!(
        !observations.iter().any(|o| o.outcome == Outcome::Fail),
        "{observations:?}"
    );
    drop(reader);
    drop(writer);
    admin
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE; DROP ROLE {role}"))
        .unwrap();
}

#[test]
fn parallel_reader_connection_limit_keeps_the_busy_refusal() {
    let Some(mut f) = crate::pg_doctor::Fixture::new("reader_limit") else {
        return;
    };
    let storage = Storage::new(f.writer.as_ref().unwrap().storage.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    save.accept(
        FinalizedObject::new(
            ObjectRole::WholeFile,
            encode_whole_file_payload(b"limited reader payload").unwrap(),
        )
        .unwrap(),
    )
    .unwrap();
    save.finish().unwrap();
    let role = f.role();
    let password = "parallel-reader-fixture-only";
    f.admin
        .batch_execute(&format!(
            "ALTER ROLE {role} LOGIN CONNECTION LIMIT 1 PASSWORD '{password}'"
        ))
        .unwrap();
    let mut selection = f.selection.clone();
    selection.url = conninfo::with_option(&selection.url, "user", &role);
    selection.url = conninfo::with_option(&selection.url, "password", password);
    let deadline = Instant::now() + Duration::from_secs(10);
    let reader = PostgresHandles::open_diagnostic(
        &selection,
        crate::pg_doctor::BINDING,
        [71; 32],
        Some(deadline),
        &mut fixture_resolver,
    )
    .unwrap();
    let result = reader.diagnose(
        Options {
            deadline: Some(deadline),
            ..Options::default()
        },
        &mut |_| {},
    );
    assert_eq!(result, Err(layerfs_storage::port::PersistenceError::Busy));
}

#[path = "../support/digests.rs"]
mod digests;

#[test]
fn digest_failures_follow_hint_order_and_stop_at_cancellation() {
    let Some(mut f) = crate::pg_doctor::Fixture::new("digest_order") else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return;
    };
    let storage = Storage::new(f.writer.as_ref().unwrap().storage.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    save.accept(digests::file()).unwrap();
    save.finish().unwrap();
    let rows = digests::rows(|n| format!("decode(repeat('{n:02x}',32),'hex')"));
    let mut tx = f.admin.transaction().unwrap();
    tx.batch_execute(&format!(
        "SET LOCAL search_path={}; SET LOCAL session_replication_role=replica;
         ALTER TABLE object_location DROP CONSTRAINT object_location_role_check; {rows}",
        f.selection.schema
    ))
    .unwrap();
    tx.commit().unwrap();
    digests::check(|options, emit| f.reader().diagnose(options, emit));
}

#[test]
fn diagnostic_reports_a_duplicate_locator_whose_pack_is_missing() {
    let Some(mut f) = crate::pg_doctor::Fixture::new("orphan_locator") else {
        return;
    };
    let storage = Storage::new(f.writer.as_ref().unwrap().storage.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    save.accept(
        FinalizedObject::new(
            ObjectRole::WholeFile,
            encode_whole_file_payload(b"retained orphan locator fixture").unwrap(),
        )
        .unwrap(),
    )
    .unwrap();
    save.finish().unwrap();
    let schema = &f.selection.schema;
    // In the isolated fixture, retain the valid row and add a duplicate
    // with a positive pack ID that the inventory can never resolve.
    let mut mutation = f.admin.transaction().unwrap();
    mutation
        .batch_execute(&format!(
            "SET LOCAL session_replication_role=replica; DROP INDEX {schema}.object_location_object_id"
        ))
        .unwrap();
    let insert = format!(
        "INSERT INTO {schema}.object_location(pack_id,canonical_length,role,group_number,record_number,object_id,ancestors)
         SELECT 9223372036854775807,canonical_length,role,group_number,record_number,object_id,ancestors
         FROM {schema}.object_location"
    );
    assert_eq!(mutation.execute(&insert, &[]).unwrap(), 1);
    mutation.commit().unwrap();
    let reader = f.reader();
    let (result, observations) = crate::pg_doctor::audit(&reader, false);
    result.unwrap();
    assert!(
        crate::pg_doctor::has(&observations, "store.objects", Outcome::Fail),
        "{observations:?}"
    );
}
