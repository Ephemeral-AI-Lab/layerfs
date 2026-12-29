//! The steps' frozen texts (#804 rule 5). Step 6 -> 7 reads the schema-6
//! source every schema-6 build wrote, with or without Init's acquisition
//! tables, and its live column definition: a fresh Store's (`attempt` before
//! `history_serial`), or the one an earlier release left when it upgraded an
//! older Store (`attempt` after `history_serial`, where `ADD COLUMN` puts
//! it). Steps 6 -> 7 and 7 -> 8 change indexes, sequences and rows only, so
//! schemas 7 and 8 keep schema 6's column definitions. Shipped texts copied
//! once and never edited (rule 9).
use sha2::Digest;

/// The GC and acquisition scripts of schemas 6 to 8: one text each.
const GC: &str = include_str!("../../../../sql/upgrade/postgresql/v6/gc.sql");
const ACQUISITION: &str = include_str!("../../../../sql/upgrade/postgresql/v6/acquisition.sql");
/// Schema 6's Store tables (the author-to-caller rename).
const V6_SCHEMA: &str = include_str!("../../../../sql/upgrade/postgresql/v6/schema.sql");
/// The live columns of a schema-6 Store a schema-6 build created.
const V6_COLUMNS: &str = include_str!("../../../../sql/upgrade/postgresql/v6/columns.txt");
/// The live columns of a schema-6 Store an earlier release upgraded from
/// schema 3.
const V6_UPGRADED_COLUMNS: &str =
    include_str!("../../../../sql/upgrade/postgresql/v6/columns_upgraded.txt");
/// Schema 7's Store tables (#389 stage A: `UNIQUE (object_id)` on
/// `object_location`); its GC, acquisition and column definitions match
/// schema 6's.
const V7_SCHEMA: &str = include_str!("../../../../sql/upgrade/postgresql/v7/schema.sql");
/// Schema 8's Store tables (#1417: `object_location_prefix` dropped); its
/// GC, acquisition and column definitions match schema 7's.
const V8_SCHEMA: &str = include_str!("../../../../sql/upgrade/postgresql/v8/schema.sql");

/// The variants step 6 -> 7 accepts: a schema-6 Store a schema-6 build
/// created, and one an earlier release upgraded from schema 3.
pub(crate) const VARIANTS_6: [&str; 2] = ["6", "6-upgraded"];
/// The variants step 7 -> 8 accepts: a schema-7 Store a schema-7 build
/// created, and one upgraded from schema 3.
pub(crate) const VARIANTS_7: [&str; 2] = ["7", "7-upgraded"];

/// The version CHECKs the step drops and re-adds, by their generated names.
pub(crate) const VERSION_CHECKS: [(&str, &str); 2] = [
    ("history_meta", "history_meta_schema_version_check"),
    ("store_policy", "store_policy_schema_version_check"),
];

fn columns(text: &str, acquisition: bool) -> String {
    match acquisition {
        true => text.to_owned(),
        false => text
            .split_inclusive('\n')
            .filter(|line| !line.starts_with("init_"))
            .collect(),
    }
}

/// The source a schema-6 Store records.
pub(crate) fn source_v6(acquisition: bool) -> String {
    match acquisition {
        true => format!("{V6_SCHEMA}{GC}{ACQUISITION}"),
        false => format!("{V6_SCHEMA}{GC}"),
    }
}

/// The live column definition of a schema-6 Store: one a schema-6 build
/// created, or (`upgraded`) one upgraded from schema 3.
pub(crate) fn columns_v6(acquisition: bool, upgraded: bool) -> String {
    match upgraded {
        true => columns(V6_UPGRADED_COLUMNS, acquisition),
        false => columns(V6_COLUMNS, acquisition),
    }
}

/// Lowercase hex sha256 of `text`, as `encode(sha256(convert_to(t,'UTF8')),'hex')`.
pub(crate) fn sha256_hex(text: &str) -> String {
    let digest = sha2::Sha256::digest(text.as_bytes());
    let mut out = String::with_capacity(64);
    for byte in digest.iter() {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// The schema-7 source step 6 -> 7 records: what a fresh schema-7 Store
/// records.
pub(crate) fn source_v7(acquisition: bool) -> String {
    match acquisition {
        true => format!("{V7_SCHEMA}{GC}{ACQUISITION}"),
        false => format!("{V7_SCHEMA}{GC}"),
    }
}

/// The live column definition step 6 -> 7 leaves (identical to schema 6's:
/// adding the unique index on `object_location(object_id)` adds no column).
pub(crate) fn columns_v7(acquisition: bool, upgraded: bool) -> String {
    columns_v6(acquisition, upgraded)
}

/// The schema-8 source step 7 -> 8 records: what a fresh schema-8 Store
/// records.
pub(crate) fn source_v8(acquisition: bool) -> String {
    match acquisition {
        true => format!("{V8_SCHEMA}{GC}{ACQUISITION}"),
        false => format!("{V8_SCHEMA}{GC}"),
    }
}

/// The live column definition step 7 -> 8 leaves (identical to schema 7's:
/// dropping an index removes no column).
pub(crate) fn columns_v8(acquisition: bool, upgraded: bool) -> String {
    columns_v7(acquisition, upgraded)
}
