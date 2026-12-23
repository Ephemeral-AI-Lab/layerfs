//! The steps' frozen texts (#804 rule 5). Step 3 -> 4: the schema-3 source
//! every schema-3 build wrote after the `25c261b205` revert (through
//! dcd0fa2c30), with or without Init's acquisition tables, its live column
//! definition, and the schema-4 source and column definition the step
//! produces (`attempt` appended after `history_serial`, where `ADD COLUMN`
//! puts it). Step 4 -> 5 (#1104): the live column definition of a schema-4
//! Store a schema-4 build created (`attempt` before `history_serial`), and
//! the schema-5 source and the two column definitions the step produces
//! from either schema-4 order (`author` appended last). Step 5 -> 6 renames
//! `author` to `caller` in place, so the schema-6 column definitions are the
//! schema-5 ones with that one line renamed in the same place. Steps 6 -> 7
//! and 7 -> 8 change indexes, sequences and rows only, so schemas 7 and 8
//! keep schema 6's column definitions. Shipped texts
//! copied once and never edited (rule 9).
use sha2::Digest;

const V3_SCHEMA: &str = include_str!("../../../../sql/upgrade/postgresql/v3/schema.sql");
const V3_GC: &str = include_str!("../../../../sql/upgrade/postgresql/v3/gc.sql");
const V3_ACQUISITION: &str = include_str!("../../../../sql/upgrade/postgresql/v3/acquisition.sql");
const V3_COLUMNS: &str = include_str!("../../../../sql/upgrade/postgresql/v3/columns.txt");
/// Schema 4's Store tables; its GC and acquisition scripts are schema 3's.
const V4_SCHEMA: &str = include_str!("../../../../sql/upgrade/postgresql/v4/schema.sql");
const V4_COLUMNS: &str = include_str!("../../../../sql/upgrade/postgresql/v4/columns.txt");
/// The live columns of a schema-4 Store a schema-4 build created.
const V4_FRESH_COLUMNS: &str =
    include_str!("../../../../sql/upgrade/postgresql/v4/columns_fresh.txt");
/// Schema 5's Store tables (#1104); its GC and acquisition scripts are
/// schema 3's.
const V5_SCHEMA: &str = include_str!("../../../../sql/upgrade/postgresql/v5/schema.sql");
/// The live columns step 4 -> 5 leaves on a Store a schema-4 build created:
/// exactly a fresh schema-5 Store's.
const V5_COLUMNS: &str = include_str!("../../../../sql/upgrade/postgresql/v5/columns.txt");
/// The live columns step 4 -> 5 leaves on a Store step 3 -> 4 converted.
const V5_UPGRADED_COLUMNS: &str =
    include_str!("../../../../sql/upgrade/postgresql/v5/columns_upgraded.txt");
/// Schema 6's Store tables (the author-to-caller rename); its GC and
/// acquisition scripts are schema 3's.
const V6_SCHEMA: &str = include_str!("../../../../sql/upgrade/postgresql/v6/schema.sql");
/// The live columns step 5 -> 6 leaves on a Store a schema-5 build created:
/// exactly a fresh schema-6 Store's.
const V6_COLUMNS: &str = include_str!("../../../../sql/upgrade/postgresql/v6/columns.txt");
/// The live columns step 5 -> 6 leaves on a Store the chain brought to
/// schema 5 through step 3 -> 4.
const V6_UPGRADED_COLUMNS: &str =
    include_str!("../../../../sql/upgrade/postgresql/v6/columns_upgraded.txt");
/// Schema 7's Store tables (#389 stage A: `UNIQUE (object_id)` on
/// `object_location`); its GC, acquisition and column definitions match
/// schema 6's.
const V7_SCHEMA: &str = include_str!("../../../../sql/upgrade/postgresql/v7/schema.sql");
/// Schema 8's Store tables (#1417: `object_location_prefix` dropped); its
/// GC, acquisition and column definitions match schema 7's.
const V8_SCHEMA: &str = include_str!("../../../../sql/upgrade/postgresql/v8/schema.sql");

/// The recorded-source variant step 3 -> 4 accepts.
pub(crate) const VARIANT: &str = "25c261b205";
/// The variants step 4 -> 5 accepts: a schema-4 Store a schema-4 build
/// created, and one step 3 -> 4 converted (its `attempt` after
/// `history_serial`). Both record the one schema-4 source.
pub(crate) const VARIANTS_4: [&str; 2] = ["4", "4-upgraded"];
/// The variants step 5 -> 6 accepts: a schema-5 Store a schema-5 build
/// created, and one the chain brought to schema 5 through step 3 -> 4.
pub(crate) const VARIANTS_5: [&str; 2] = ["5", "5-upgraded"];
/// The variants step 6 -> 7 accepts: a schema-6 Store a schema-6 build
/// created, and one the chain brought to schema 6 through step 3 -> 4.
pub(crate) const VARIANTS_6: [&str; 2] = ["6", "6-upgraded"];
/// The variants step 7 -> 8 accepts: a schema-7 Store a schema-7 build
/// created, and one the chain brought to schema 7 through step 3 -> 4.
pub(crate) const VARIANTS_7: [&str; 2] = ["7", "7-upgraded"];

/// The version CHECKs the step drops and re-adds, by their generated names.
pub(crate) const VERSION_CHECKS: [(&str, &str); 2] = [
    ("history_meta", "history_meta_schema_version_check"),
    ("store_policy", "store_policy_schema_version_check"),
];

/// The schema-3 source, with or without the acquisition tables.
pub(crate) fn source_v3(acquisition: bool) -> String {
    match acquisition {
        true => format!("{V3_SCHEMA}{V3_GC}{V3_ACQUISITION}"),
        false => format!("{V3_SCHEMA}{V3_GC}"),
    }
}

/// The schema-4 source the step records: what a fresh schema-4 Store records.
pub(crate) fn source_v4(acquisition: bool) -> String {
    match acquisition {
        true => format!("{V4_SCHEMA}{V3_GC}{V3_ACQUISITION}"),
        false => format!("{V4_SCHEMA}{V3_GC}"),
    }
}

fn columns(text: &str, acquisition: bool) -> String {
    match acquisition {
        true => text.to_owned(),
        false => text
            .split_inclusive('\n')
            .filter(|line| !line.starts_with("init_"))
            .collect(),
    }
}

/// The schema-5 source step 4 -> 5 records: what a fresh schema-5 Store
/// records.
pub(crate) fn source_v5(acquisition: bool) -> String {
    match acquisition {
        true => format!("{V5_SCHEMA}{V3_GC}{V3_ACQUISITION}"),
        false => format!("{V5_SCHEMA}{V3_GC}"),
    }
}

/// The schema-6 source step 5 -> 6 records: what a fresh schema-6 Store
/// records.
pub(crate) fn source_v6(acquisition: bool) -> String {
    match acquisition {
        true => format!("{V6_SCHEMA}{V3_GC}{V3_ACQUISITION}"),
        false => format!("{V6_SCHEMA}{V3_GC}"),
    }
}

/// The live column definition of a schema-3 Store (`schema.rs` `definition`).
pub(crate) fn columns_v3(acquisition: bool) -> String {
    columns(V3_COLUMNS, acquisition)
}

/// The exact column definition step 3 -> 4 leaves.
pub(crate) fn columns_v4(acquisition: bool) -> String {
    columns(V4_COLUMNS, acquisition)
}

/// The live column definition of a schema-4 Store: one a schema-4 build
/// created, or (`upgraded`) the one step 3 -> 4 leaves.
pub(crate) fn columns_v4_of(acquisition: bool, upgraded: bool) -> String {
    match upgraded {
        true => columns_v4(acquisition),
        false => columns(V4_FRESH_COLUMNS, acquisition),
    }
}

/// The exact column definition step 4 -> 5 leaves on a schema-4 Store a
/// schema-4 build created, or (`upgraded`) on one step 3 -> 4 converted.
pub(crate) fn columns_v5(acquisition: bool, upgraded: bool) -> String {
    match upgraded {
        true => columns(V5_UPGRADED_COLUMNS, acquisition),
        false => columns(V5_COLUMNS, acquisition),
    }
}

/// The exact column definition step 5 -> 6 leaves: the schema-5 definition
/// of either order with the `author` line renamed in the same place.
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
        true => format!("{V7_SCHEMA}{V3_GC}{V3_ACQUISITION}"),
        false => format!("{V7_SCHEMA}{V3_GC}"),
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
        true => format!("{V8_SCHEMA}{V3_GC}{V3_ACQUISITION}"),
        false => format!("{V8_SCHEMA}{V3_GC}"),
    }
}

/// The live column definition step 7 -> 8 leaves (identical to schema 7's:
/// dropping an index removes no column).
pub(crate) fn columns_v8(acquisition: bool, upgraded: bool) -> String {
    columns_v7(acquisition, upgraded)
}
