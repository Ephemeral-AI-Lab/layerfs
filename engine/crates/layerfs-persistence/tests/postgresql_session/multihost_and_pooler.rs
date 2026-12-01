//! #812 and #813 regressions:
//! - Writable sessions refuse multi-host / multi-`hostaddr` / multi-`port` URLs
//!   and `load_balance_hosts=random` as `Malformed` before dialing, while
//!   read-only opens and single `localhost` remain accepted.
//! - Behind a transaction pooler (`LAYERFS_TEST_PGBOUNCER_TX_URL`), writable
//!   open is refused outright as `transaction-pooled PostgreSQL connection`;
//!   behind a session pooler (`LAYERFS_TEST_PGBOUNCER_SESSION_URL`), writable
//!   open, mount registration and release work cleanly with zero leaked keys.
//! - The unlock SQL guards (`mount/unlock.sql`, `gc/unlock_session.sql`) never
//!   release another backend's live advisory keys when executed on a foreign
//!   backend.
use crate::support::pg::{project, url, Schema};
use layerfs_history::records::{GcIntent, GcIntentKind, GcScopeKind};
use layerfs_history::{HistoryCatalog, HistoryCatalogConfig};
use layerfs_persistence::{PostgresHandles, PostgresSelection};
use layerfs_storage::{port::PersistenceError, StoragePolicy};

const BINDING: &[u8] = b"postgresql-812-813";
const CURSOR: [u8; 32] = [81; 32];

#[test]
fn writable_open_and_create_refuse_multihost_urls_as_malformed() {
    let multihost_urls = [
        "postgres://127.0.0.1:1,127.0.0.1:2/db?sslmode=disable",
        "host=127.0.0.1,127.0.0.1 port=1,2 dbname=db sslmode=disable",
        "host=127.0.0.1 hostaddr=127.0.0.1,127.0.0.2 dbname=db sslmode=disable",
        "postgres://127.0.0.1:1/db?sslmode=disable&port=1,2",
        "postgres://127.0.0.1:1/db?sslmode=disable&load_balance_hosts=random",
    ];
    for candidate in multihost_urls {
        let selection = PostgresSelection::new(candidate, "lfs_812_test");
        let open = PostgresHandles::open_writable(&selection, BINDING, CURSOR);
        assert!(
            matches!(open, Err(PersistenceError::Malformed)),
            "open_writable must refuse {candidate} as Malformed"
        );
        let created = PostgresHandles::create(
            &selection,
            StoragePolicy::frozen_default(),
            &HistoryCatalogConfig {
                binding_key: BINDING.to_vec(),
                cursor_key: CURSOR,
                incarnation: 1,
            },
        );
        assert!(
            matches!(created, Err(PersistenceError::Malformed)),
            "create must refuse {candidate} as Malformed"
        );
    }
    // Read-only open does not refuse a multi-host URL as Malformed (it fails
    // dialing unreachable port 1 instead).
    let ro_selection = PostgresSelection::new(
        "postgres://127.0.0.1:1,127.0.0.1:2/db?sslmode=disable&connect_timeout=1",
        "lfs_812_test",
    );
    let ro = PostgresHandles::open_read_only(&ro_selection, BINDING, CURSOR);
    assert!(
        !matches!(ro, Err(PersistenceError::Malformed)),
        "open_read_only must not refuse multi-host URL as Malformed"
    );
}

#[test]
fn unlock_sql_guard_never_releases_another_backends_advisory_key() {
    let Some(pg_url) = url() else { return };
    let mut holder = postgres::Client::connect(&pg_url, postgres::NoTls).unwrap();
    let mut foreign = postgres::Client::connect(&pg_url, postgres::NoTls).unwrap();
    let holder_pid: i64 = holder
        .query_one("SELECT pg_backend_pid()::bigint", &[])
        .unwrap()
        .get(0);
    let foreign_pid: i64 = foreign
        .query_one("SELECT pg_backend_pid()::bigint", &[])
        .unwrap()
        .get(0);
    assert_ne!(holder_pid, foreign_pid);

    let key: i64 = 0x0813_0000_0000_0001_i64 ^ i64::from(std::process::id());
    let locked: bool = holder
        .query_one("SELECT pg_try_advisory_lock_shared($1)", &[&key])
        .unwrap()
        .get(0);
    assert!(locked);

    // Simulate #813 tx-steal at the SQL layer: another backend holds a key, and
    // a session whose expected_pid is `foreign_pid` mistakenly lands on
    // `holder`'s backend and runs `mount/unlock.sql` or `gc/unlock_session.sql`.
    let token = "test-release-token";
    holder
        .query_one(
            "SELECT set_config('layerfs.released', $1, false)",
            &[&token],
        )
        .unwrap();
    let keys = vec![key];
    let modes = vec![true];

    let mount_unlock_sql = include_str!("../../sql/postgresql/mount/unlock.sql");
    let row = holder
        .query_one(mount_unlock_sql, &[&keys, &modes, &token, &foreign_pid])
        .unwrap();
    let released: bool = row.get(0);
    let ran_pid: i64 = row.get(1);
    assert!(!released, "foreign expected_pid must not unlock");
    assert_eq!(ran_pid, holder_pid);

    // Missing/mismatched `layerfs.released` (DELETE ran on backend A, unlock
    // landed on backend B) returns 0 rows without releasing any key.
    let empty_rows = holder
        .query(
            mount_unlock_sql,
            &[&keys, &modes, &"other-backend-token", &holder_pid],
        )
        .unwrap();
    assert!(
        empty_rows.is_empty(),
        "missing layerfs.released token must return 0 rows"
    );

    let gc_unlock_sql = include_str!("../../sql/postgresql/gc/unlock_session.sql");
    let row = holder
        .query_one(gc_unlock_sql, &[&keys, &modes, &foreign_pid])
        .unwrap();
    let released: bool = row.get(0);
    let ran_pid: i64 = row.get(1);
    assert!(!released, "foreign expected_pid must not unlock");
    assert_eq!(ran_pid, holder_pid);

    // Verify holder's advisory lock is still intact (an exclusive try-lock from
    // `foreign` MUST fail).
    let stolen: bool = foreign
        .query_one("SELECT pg_try_advisory_lock($1)", &[&key])
        .unwrap()
        .get(0);
    assert!(!stolen, "holder's live advisory key must remain held");

    // Matching expected_pid unlocks cleanly.
    let row = holder
        .query_one(mount_unlock_sql, &[&keys, &modes, &token, &holder_pid])
        .unwrap();
    let released: bool = row.get(0);
    assert!(released, "matching expected_pid must unlock");
}

#[test]
fn transaction_pooler_refuses_writable_open_and_session_pooler_succeeds() {
    let Some(pg_url) = url() else { return };
    let tx_url = std::env::var("LAYERFS_TEST_PGBOUNCER_TX_URL").ok();
    let session_url = std::env::var("LAYERFS_TEST_PGBOUNCER_SESSION_URL").ok();
    if tx_url.is_none() && session_url.is_none() {
        eprintln!(
            "NOT_RUN: LAYERFS_TEST_PGBOUNCER_TX_URL and LAYERFS_TEST_PGBOUNCER_SESSION_URL are unset"
        );
        return;
    }

    let schema = Schema::new(pg_url, "pooler_813");
    let binding = format!("postgresql-pooler-813-{}", std::process::id()).into_bytes();
    let direct = schema.create(&binding, CURSOR);
    let (stack, branch, _genesis) = project(&direct.history, 1);
    drop(direct);

    if let Some(tx_url) = tx_url {
        let selection = PostgresSelection::new(&tx_url, &schema.name);
        let result = PostgresHandles::open_writable(&selection, &binding, CURSOR);
        match result {
            Err(PersistenceError::Refused { status }) => {
                assert!(
                    status.contains("transaction-pooled PostgreSQL connection"),
                    "unexpected refusal: {status}"
                );
            }
            Ok(_) => panic!("open_writable must refuse transaction-pooled connection"),
            Err(other) => panic!("expected Refused(transaction-pooled), got {other:?}"),
        }

        // `create` must refuse a transaction pooler BEFORE creating any schema.
        let fresh_schema = format!("lfs_813_tx_create_{}", std::process::id());
        let create_selection = PostgresSelection::new(&tx_url, &fresh_schema);
        let created = PostgresHandles::create(
            &create_selection,
            StoragePolicy::frozen_default(),
            &HistoryCatalogConfig {
                binding_key: binding.clone(),
                cursor_key: CURSOR,
                incarnation: 1,
            },
        );
        match created {
            Err(PersistenceError::Refused { status }) => {
                assert!(
                    status.contains("transaction-pooled PostgreSQL connection"),
                    "unexpected create refusal: {status}"
                );
            }
            Ok(_) => panic!("create must refuse transaction-pooled connection"),
            Err(other) => panic!("expected Refused(transaction-pooled), got {other:?}"),
        }
        let mut admin = schema.admin();
        let exists: i64 = admin
            .query_one(
                "SELECT count(*) FROM pg_namespace WHERE nspname = $1",
                &[&fresh_schema],
            )
            .unwrap()
            .get(0);
        assert_eq!(
            exists, 0,
            "refused create behind transaction pooler must leave no schema behind"
        );
    }

    if let Some(session_url) = session_url {
        let selection = PostgresSelection::new(&session_url, &schema.name);
        let handles = PostgresHandles::open_writable(&selection, &binding, CURSOR)
            .expect("session pooler must allow writable open");
        let mount = GcIntent::shared(
            [13; 16],
            GcIntentKind::Mount,
            GcScopeKind::Branch,
            branch.as_slice(),
        )
        .in_project(stack.as_slice())
        .named(Some("proj"), Some("work"))
        .owned(Some("runtime-813"), Some("boot-813"));
        handles.history.gc_register(&mount).unwrap();
        handles.history.gc_release(&mount.op_id).unwrap();
        drop(handles);

        let mut admin = schema.admin();
        let leaked: i64 = admin
            .query_one(
                "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND granted \
                 AND pid <> pg_backend_pid()",
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(leaked, 0, "session pooler must leave zero leaked keys");
    }
}
