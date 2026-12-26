//! #63: what each PostgreSQL open check refuses (`PostgresCheck`). Both
//! refuse a wrong binding, incarnation, identity format or schema version;
//! only the full check reads the columns, so only it refuses one changed by
//! hand. Each open costs one round trip after connecting.
//! Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use layerfs_history::HistoryCatalogConfig;
use layerfs_persistence::internals::postgresql_open_texts;
use layerfs_persistence::{PostgresCheck, PostgresHandles, PostgresSelection};
use layerfs_storage::{port::PersistenceError, StoragePolicy};

const BINDING: &[u8] = b"postgresql-open-check";
const CURSOR: [u8; 32] = [61; 32];

struct Schema {
    url: String,
    selection: PostgresSelection,
}
impl Schema {
    fn new(url: String, tag: &str) -> Self {
        let name = format!("lfs63_{tag}_{}", std::process::id());
        let schema = Self {
            selection: PostgresSelection::new(&url, &name),
            url,
        };
        schema.sql(&format!("DROP SCHEMA IF EXISTS {name} CASCADE"));
        PostgresHandles::create(
            &schema.selection,
            StoragePolicy::frozen_default(),
            &HistoryCatalogConfig {
                binding_key: BINDING.to_vec(),
                cursor_key: CURSOR,
                incarnation: 3,
            },
        )
        .unwrap();
        schema
    }
    fn sql(&self, sql: &str) {
        let mut client = postgres::Client::connect(&self.url, postgres::NoTls).unwrap();
        client.batch_execute(sql).unwrap();
    }
    fn open(&self, check: PostgresCheck, binding: &[u8]) -> Result<(), PersistenceError> {
        let selection = self.selection.clone().with_check(check);
        PostgresHandles::open_read_only(&selection, binding, CURSOR).map(|handles| {
            let work = handles.diagnostics().unwrap();
            assert_eq!(
                (work.connects, work.round_trips, work.prepares),
                (1, 1, 0),
                "{check:?}: one connection, one round trip, nothing prepared"
            );
        })
    }
}
impl Drop for Schema {
    fn drop(&mut self) {
        let _ = postgres::Client::connect(&self.url, postgres::NoTls).and_then(|mut c| {
            c.batch_execute(&format!(
                "DROP SCHEMA IF EXISTS {} CASCADE",
                self.selection.schema
            ))
        });
    }
}

fn url() -> Option<String> {
    let url = std::env::var("LAYERFS_TEST_POSTGRES_URL").ok();
    if url.is_none() {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
    }
    url
}

const CHECKS: [PostgresCheck; 2] = [PostgresCheck::Full, PostgresCheck::Light];

#[test]
fn both_checks_open_a_store_and_refuse_another_binding() {
    let Some(url) = url() else { return };
    let schema = Schema::new(url, "binding");
    for check in CHECKS {
        schema.open(check, BINDING).unwrap();
        assert!(
            schema.open(check, b"another-binding").is_err(),
            "{check:?} refuses another Store's binding"
        );
    }
    // the reach check's attach reads the binding without knowing it
    let light = schema.selection.clone().with_check(PostgresCheck::Light);
    let (found, handles) = PostgresHandles::attach_read_only(&light, CURSOR).unwrap();
    assert_eq!(found, BINDING);
    assert!(!handles.storage.server_version().is_empty());
}

#[test]
fn both_checks_refuse_a_changed_incarnation_or_schema_version() {
    let Some(url) = url() else { return };
    let schema = Schema::new(url, "meta");
    let s = &schema.selection.schema;
    // the rows' own CHECK constraints would refuse these hand changes
    schema.sql(&format!(
        "ALTER TABLE {s}.history_meta DROP CONSTRAINT history_meta_catalog_incarnation_check, \
         DROP CONSTRAINT history_meta_schema_version_check, \
         DROP CONSTRAINT history_meta_identity_format_check; \
         ALTER TABLE {s}.store_policy DROP CONSTRAINT store_policy_schema_version_check"
    ));
    schema.sql(&format!(
        "UPDATE {s}.history_meta SET catalog_incarnation=0"
    ));
    for check in CHECKS {
        assert!(
            schema.open(check, BINDING).is_err(),
            "{check:?}: incarnation"
        );
    }
    schema.sql(&format!(
        "UPDATE {s}.history_meta SET catalog_incarnation=3, schema_version=1"
    ));
    for check in CHECKS {
        // a schema version 1 schema (rows, before #91's blocks) is refused
        assert!(schema.open(check, BINDING).is_err(), "{check:?}: version");
    }
    schema.sql(&format!(
        "UPDATE {s}.history_meta SET schema_version=8, identity_format=2"
    ));
    for check in CHECKS {
        assert!(schema.open(check, BINDING).is_err(), "{check:?}: format");
    }
    schema.sql(&format!("UPDATE {s}.history_meta SET identity_format=3"));
    for check in CHECKS {
        schema.open(check, BINDING).unwrap();
    }
    // a policy row that does not validate is refused at open
    schema.sql(&format!("UPDATE {s}.store_policy SET schema_version=9"));
    for check in CHECKS {
        assert_eq!(
            schema.open(check, BINDING).err(),
            Some(PersistenceError::Malformed),
            "{check:?}: policy"
        );
    }
}

#[test]
fn only_the_full_check_reads_the_live_definition() {
    let Some(url) = url() else { return };
    let schema = Schema::new(url, "columns");
    let s = &schema.selection.schema;
    schema.sql(&format!("ALTER TABLE {s}.reach ADD COLUMN extra bigint"));
    assert!(schema.open(PostgresCheck::Full, BINDING).is_err());
    schema.open(PostgresCheck::Light, BINDING).unwrap();
    // a version 1 wide location column (#90 narrowed `role` to smallint):
    // only the full check sees the type
    schema.sql(&format!(
        "ALTER TABLE {s}.reach DROP COLUMN extra; \
         ALTER TABLE {s}.object_location ALTER COLUMN role TYPE bigint"
    ));
    assert!(schema.open(PostgresCheck::Full, BINDING).is_err());
    schema.open(PostgresCheck::Light, BINDING).unwrap();
    schema.sql(&format!(
        "ALTER TABLE {s}.object_location ALTER COLUMN role TYPE smallint; \
         ALTER TABLE {s}.reach ADD COLUMN extra bigint"
    ));
    schema.open(PostgresCheck::Light, BINDING).unwrap();
    // an acquisition table gone: the full check sees the table set, the
    // light one the three names, so both refuse
    schema.sql(&format!(
        "ALTER TABLE {s}.reach DROP COLUMN extra; DROP TABLE {s}.init_entry"
    ));
    for check in CHECKS {
        assert!(schema.open(check, BINDING).is_err(), "{check:?}: tables");
    }
}

#[test]
fn open_and_create_count_connect_wall_probe_connects_and_returned_bytes() {
    let Some(url) = url() else { return };
    let name = format!("lfs290_r0_{}", std::process::id());
    let selection = PostgresSelection::new(&url, &name);
    let mut admin = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    admin
        .batch_execute(&format!("DROP SCHEMA IF EXISTS {name} CASCADE"))
        .unwrap();
    let created = PostgresHandles::create(
        &selection,
        StoragePolicy::frozen_default(),
        &HistoryCatalogConfig {
            binding_key: BINDING.to_vec(),
            cursor_key: CURSOR,
            incarnation: 3,
        },
    )
    .unwrap();
    let create_work = created.diagnostics().unwrap();
    assert_eq!(
        create_work.probe_connects, 1,
        "create runs one pooler probe"
    );
    assert!(create_work.connect_ns > 0, "create records connect wall");
    assert!(
        create_work.returned_bytes > 0,
        "create records returned bytes"
    );
    drop(created);

    let opened = PostgresHandles::open_read_only(&selection, BINDING, CURSOR).unwrap();
    let read_work = opened.diagnostics().unwrap();
    assert_eq!(
        (read_work.connects, read_work.probe_connects),
        (1, 0),
        "read-only open runs zero pooler probes"
    );
    assert!(
        read_work.connect_ns > 0,
        "read-only open records connect wall"
    );
    assert!(
        read_work.returned_bytes > 0,
        "read-only open records returned bytes"
    );
    drop(opened);

    let writable = PostgresHandles::open_writable(&selection, BINDING, CURSOR).unwrap();
    let write_work = writable.diagnostics().unwrap();
    assert!(
        write_work.probe_connects <= 1,
        "writable open runs at most one pooler probe"
    );
    assert!(
        write_work.connect_ns > 0,
        "writable open records connect wall"
    );
    assert!(
        write_work.returned_bytes > 0,
        "writable open records returned bytes"
    );
    drop(writable);

    let _ = admin.batch_execute(&format!("DROP SCHEMA IF EXISTS {name} CASCADE"));
}

/// The rows the full check reads are those of the information schema, for
/// every kind of table and column type and for a role that may use few.
#[test]
fn the_full_check_reads_the_rows_of_the_information_schema() {
    const VIEWS: [&str; 2] = [
        "SELECT table_name::text FROM information_schema.tables \
         WHERE table_schema=current_schema() AND table_type='BASE TABLE' ORDER BY table_name",
        "SELECT table_name::text,column_name::text,data_type::text,is_nullable::text \
         FROM information_schema.columns WHERE table_schema=current_schema() \
         ORDER BY table_name,ordinal_position",
    ];
    let Some(url) = url() else { return };
    let schema = Schema::new(url, "rows");
    let (s, role) = (&schema.selection.schema, "lfs63_rows_reader");
    let compare = |what: &str, role: &str| {
        let mut client = postgres::Client::connect(&schema.url, postgres::NoTls).unwrap();
        let search = format!("SET search_path TO {s}; SET ROLE {role}");
        client.batch_execute(&search).unwrap();
        let mut read = |sql: &str| -> Vec<Vec<String>> {
            let rows = client.query(sql, &[]).unwrap();
            let cells = |row: &postgres::Row| (0..row.len()).map(|at| row.get(at)).collect();
            rows.iter().map(cells).collect()
        };
        let [tables, columns] = VIEWS.map(&mut read);
        let ours = postgresql_open_texts().map(&mut read);
        assert_eq!(ours, [tables.clone(), columns.clone()], "{what}");
        (tables.len(), columns.len())
    };
    let (tables, columns) = compare("a new Store", "NONE");
    assert!(tables == 30 && columns > 200, "{tables} {columns}");
    schema.sql(&format!(
        "SET search_path TO {s}; \
         CREATE DOMAIN short AS smallint; CREATE DOMAIN given AS text NOT NULL; \
         CREATE DOMAIN list AS bigint[]; CREATE TYPE kind AS ENUM ('a'); \
         CREATE TYPE pair AS (a int, b text); CREATE TABLE empty (); \
         CREATE TABLE \"Odd Name\" (gone text, a short, b given, c list, d kind, e kind[], \
           f pair, g numeric(10,2), h varchar(3) NOT NULL, i timestamptz, \
           j int GENERATED ALWAYS AS IDENTITY, k int[], l name, m \"char\", n short[], o bit(3)); \
         ALTER TABLE \"Odd Name\" DROP COLUMN gone; \
         CREATE VIEW seen AS SELECT * FROM \"Odd Name\"; \
         CREATE MATERIALIZED VIEW kept AS SELECT 1 AS a; \
         CREATE TABLE parted (a int, b int) PARTITION BY LIST (a); \
         CREATE TABLE part PARTITION OF parted DEFAULT; CREATE UNLOGGED TABLE quick (a int); \
         CREATE SEQUENCE counted; CREATE INDEX ON \"Odd Name\" (a)"
    ));
    let all = compare("tables of every kind", "NONE");
    assert_eq!(all, (tables + 5, columns + 2 * 15 + 2 + 2 + 1));
    schema.sql(&format!(
        "SET search_path TO {s}; DROP ROLE IF EXISTS {role}; CREATE ROLE {role}; \
         GRANT USAGE ON SCHEMA {s} TO {role}; GRANT SELECT (a,c) ON \"Odd Name\" TO {role}; \
         GRANT INSERT ON parted TO {role}; GRANT DELETE ON quick TO {role}; \
         GRANT UPDATE ON seen TO {role}; GRANT SELECT ON branch TO {role}"
    ));
    let few = compare("a role that may use few", role);
    schema.sql(&format!("DROP OWNED BY {role}; DROP ROLE {role}"));
    assert!(few.0 == 4 && few.1 < all.1, "{few:?}");
}
