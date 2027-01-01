//! The schema-5 source as a frozen text (#804 rule 5): the scripts every
//! schema-5 build concatenated. Shipped SQL copied once and never edited
//! (rule 9); nothing here reads the current schema constants, so the schema
//! guard finds a DDL change that has no step. The next step, 5 -> 6,
//! recognizes a Store by it.
use std::cell::RefCell;

const OBJECTS: &str = include_str!("../../../../sql/upgrade/sqlite/v5/objects.sql");
const UNITS: &str = include_str!("../../../../sql/upgrade/sqlite/v5/objects_units.sql");
const UNIT_INDEX: &str = include_str!("../../../../sql/upgrade/sqlite/v5/objects_units_index.sql");
const METADATA: &str = include_str!("../../../../sql/upgrade/sqlite/v5/metadata.sql");
const LINEAGE: &str = include_str!("../../../../sql/upgrade/sqlite/v5/lineage.sql");
const MERGE_SCRATCH: &str = include_str!("../../../../sql/upgrade/sqlite/v5/merge_scratch.sql");
const DIGESTS: &str = include_str!("../../../../sql/upgrade/sqlite/v5/file_digest.sql");
const GC: &str = include_str!("../../../../sql/upgrade/sqlite/v5/gc.sql");
const ACQUISITION: &str = include_str!("../../../../sql/upgrade/sqlite/v5/acquisition.sql");
const HISTORY: &str = include_str!("../../../../sql/upgrade/sqlite/v5/history.sql");

/// `(acquisition tables, layout 0/1/2)` of a `user_version`.
pub(crate) fn selection(user_version: i64) -> (bool, i64) {
    let offset = (user_version - 16) % 20;
    (offset >= 6, offset % 6)
}

/// The source a schema-5 Store of `user_version` (96–98, 102–104) records:
/// every schema-5 build wrote these scripts, in this order.
pub(crate) fn source_v5(user_version: i64) -> String {
    let (acquisition, layout) = selection(user_version);
    let objects = match layout {
        0 => OBJECTS.to_owned(),
        1 => UNITS.to_owned(),
        _ => format!("{}{}", UNITS, UNIT_INDEX),
    };
    let version = format!("schema_version={user_version}");
    let mut scripts = vec![
        objects,
        METADATA.replace("schema_version=1", &version),
        HISTORY.replace("schema_version=1", &version),
        LINEAGE.to_owned(),
        MERGE_SCRATCH.to_owned(),
        DIGESTS.to_owned(),
        GC.to_owned(),
    ];
    if acquisition {
        scripts.push(ACQUISITION.to_owned());
    }
    scripts.concat()
}

/// One `sqlite_schema` row: `(type, name, sql)`.
pub(crate) type Row = (String, String, String);

/// The rows of `connection`'s schema in the order the engine records them.
pub(crate) fn rows(connection: &rusqlite::Connection) -> Result<Vec<Row>, rusqlite::Error> {
    let mut statement = connection.prepare(
        "SELECT type,name,sql FROM sqlite_schema WHERE substr(name,1,7)!='sqlite_' ORDER BY type,name",
    )?;
    let found = statement.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    found.collect()
}

/// The recorded definition text of `rows` (`schema.rs` `definition`).
pub(crate) fn definition(rows: &[Row]) -> String {
    let mut text = String::new();
    for (kind, name, sql) in rows {
        for part in [kind, name, sql] {
            text.push_str(part);
            text.push('\n');
        }
    }
    text
}

/// Scratch work counter for the shared schema checks.
pub(crate) fn work() -> RefCell<crate::SqlWork> {
    RefCell::new(crate::SqlWork::default())
}
