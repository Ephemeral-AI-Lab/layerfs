use crate::postgres_url::TestPostgres;

#[test]
fn parses_uri_with_and_without_login() {
    let with_creds =
        TestPostgres::parse("postgresql://alice:s3cr3t@127.0.0.1:55432/mydb?sslmode=disable");
    assert_eq!(
        with_creds.address,
        "postgresql://127.0.0.1:55432/mydb?sslmode=disable"
    );
    assert_eq!(with_creds.user, "alice");
    assert_eq!(with_creds.password, "s3cr3t");

    let user_only = TestPostgres::parse("postgres://bob@localhost:5432/app");
    assert_eq!(user_only.address, "postgres://localhost:5432/app");
    assert_eq!(user_only.user, "bob");
    assert_eq!(user_only.password, "unused");

    let no_login = TestPostgres::parse("postgresql://127.0.0.1:5432/app?sslmode=prefer");
    assert_eq!(
        no_login.address,
        "postgresql://127.0.0.1:5432/app?sslmode=prefer"
    );
    assert_eq!(no_login.user, "postgres");
    assert_eq!(no_login.password, "unused");
}

#[test]
fn parses_libpq_key_value_connection_string() {
    let kv = TestPostgres::parse(
        "host=127.0.0.1 port=55432 user=postgres dbname=postgres sslmode=disable",
    );
    assert_eq!(
        kv.address,
        "postgresql://127.0.0.1:55432/postgres?sslmode=disable"
    );
    assert_eq!(kv.user, "postgres");
    assert_eq!(kv.password, "unused");

    let kv_pass = TestPostgres::with_database(
        "host=127.0.0.1 port=5432 user=alice password='p a s s' dbname=old sslmode=require",
        "fresh_db",
    );
    assert_eq!(
        kv_pass.address,
        "postgresql://127.0.0.1:5432/fresh_db?sslmode=require"
    );
    assert_eq!(kv_pass.user, "alice");
    assert_eq!(kv_pass.password, "p a s s");
    assert_eq!(kv_pass.config.get_dbname(), Some("fresh_db"));
}

#[test]
fn preserves_hostaddr_and_defaults_omitted_dbname_to_user() {
    let hostaddr_only = TestPostgres::parse("hostaddr=192.0.2.20 user=alice");
    assert_eq!(
        hostaddr_only.address,
        "postgresql://192.0.2.20:5432/alice?sslmode=prefer"
    );
    assert_eq!(hostaddr_only.user, "alice");

    let host_and_addr = TestPostgres::parse("host=db.internal hostaddr=192.0.2.20 user=alice");
    assert_eq!(
        host_and_addr.address,
        "postgresql://db.internal:5432/alice?hostaddr=192.0.2.20&sslmode=prefer"
    );

    let encoded_db = TestPostgres::parse("host=127.0.0.1 user=alice dbname='sales?2026'");
    assert_eq!(
        encoded_db.address,
        "postgresql://127.0.0.1:5432/sales%3F2026?sslmode=prefer"
    );
}

#[test]
fn strips_percent_encoded_login_query_keys_and_swaps_database() {
    let swapped = TestPostgres::with_database(
        "postgresql://127.0.0.1:5432/old?%75ser=alice&%70assword=pw&sslmode=disable&db%6Eame=old",
        "next_db",
    );
    assert_eq!(
        swapped.address,
        "postgresql://127.0.0.1:5432/next_db?sslmode=disable"
    );
    assert_eq!(swapped.user, "alice");
    assert_eq!(swapped.password, "pw");
    assert_eq!(swapped.config.get_dbname(), Some("next_db"));
}

#[test]
#[should_panic(expected = "Unix socket libpq")]
fn rejects_unix_socket_libpq_instead_of_redirecting_to_loopback() {
    let _ = TestPostgres::parse("host=/var/run/postgresql user=alice dbname=app");
}
