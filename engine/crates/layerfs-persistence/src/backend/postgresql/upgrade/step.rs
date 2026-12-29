//! The PostgreSQL chain (#804 §4, §5.2 step 3), from the format LayerFS
//! 2.0.0 wrote: step 6 -> 7 adds the unique `object_location_object_id` key,
//! the sequences and the `store_totals` shards (#389); step 7 -> 8 drops the
//! 8-byte-prefix index that key made redundant (#1417). A step here appends
//! its statements to message 2's text; the server runs the whole text as
//! one transaction.
use super::check::Check;
use super::frozen::{self, VERSION_CHECKS};
use crate::upgrade::{Step, UpgradeError};

/// Message 2 as the chain builds it.
pub(crate) struct Context {
    pub(crate) check: Check,
    /// The version the text has brought the Store to.
    pub(crate) version: i64,
    /// Whether the Store has Init's acquisition tables (its recorded variant).
    pub(crate) acquisition: bool,
    /// Whether `commit.attempt` comes after `history_serial`, as in a Store
    /// an earlier release upgraded from schema 3.
    pub(crate) upgraded: bool,
    /// The statements so far.
    pub(crate) text: String,
}

/// The oldest PostgreSQL format with a step path: LayerFS 2.0.0's.
/// [`crate::OLD_STORE_UPGRADER`] converts an older one.
pub(crate) const FLOOR: i64 = 6;

/// The PostgreSQL chain, oldest first.
pub(crate) fn steps() -> [Step<Context>; 2] {
    [
        Step {
            from: 6,
            to: 7,
            raw: &[(6, 7)],
            variants: &frozen::VARIANTS_6,
            recognize: recognize_6,
            apply: apply_6,
        },
        Step {
            from: 7,
            to: 8,
            raw: &[(7, 8)],
            variants: &frozen::VARIANTS_7,
            recognize: recognize_7,
            apply: apply_7,
        },
    ]
}

/// Which step 6 -> 7 variant message 1 read, with whether the Store has the
/// acquisition tables and whether its columns are in an upgraded Store's
/// order.
pub(crate) fn variant_6(check: &Check) -> Option<(&'static str, bool, bool)> {
    if check.meta_version != 6 || check.policy_version != Some(6) {
        return None;
    }
    let acquisition = [true, false]
        .into_iter()
        .find(|&a| check.source_sha256 == frozen::sha256_hex(&frozen::source_v6(a)))?;
    if check.recorded_definition != check.live_definition
        || !check.attempt_index
        || check.gc_ops != 0
        || check.version_checks != 2
    {
        return None;
    }
    [
        (false, frozen::VARIANTS_6[0]),
        (true, frozen::VARIANTS_6[1]),
    ]
    .into_iter()
    .find(|&(upgraded, _)| check.live_definition == frozen::columns_v6(acquisition, upgraded))
    .map(|(upgraded, variant)| (variant, acquisition, upgraded))
}

/// Step 6 -> 7 accepts the schema-6 Store message 1 read when
/// [`variant_6`] names it.
fn recognize_6(context: &mut Context) -> Result<Option<&'static str>, UpgradeError> {
    if context.version != 6 {
        return Ok(None);
    }
    Ok(
        variant_6(&context.check).map(|(variant, acquisition, upgraded)| {
            context.acquisition = acquisition;
            context.upgraded = upgraded;
            variant
        }),
    )
}

/// Step 6 -> 7's statements (#389 stage A / round-3 item 5): builds the
/// unique index `object_location_object_id`, sequences, and 64-row
/// `store_totals` atomically inside message 2 under the GC key fence.
fn apply_6(context: &mut Context) -> Result<(), UpgradeError> {
    context.text.push_str(
        "CREATE UNIQUE INDEX object_location_object_id ON object_location (object_id);
         CREATE SEQUENCE IF NOT EXISTS history_serial_seq START WITH 1;
         SELECT setval('history_serial_seq', (SELECT next_history_serial FROM history_meta WHERE id = 1), false);
         CREATE SEQUENCE IF NOT EXISTS binding_hint_seq START WITH 1;
         SELECT setval('binding_hint_seq', coalesce((SELECT max(seq) FROM binding_hint_block), 0) + 1, false);
         ALTER TABLE store_totals DROP CONSTRAINT store_totals_id_check;
         ALTER TABLE store_totals ADD CONSTRAINT store_totals_id_check CHECK (id BETWEEN 1 AND 64);
         INSERT INTO store_totals (id) SELECT g FROM generate_series(2, 64) g ON CONFLICT (id) DO NOTHING;
         GRANT SELECT ON SEQUENCE history_serial_seq, binding_hint_seq TO PUBLIC;
         CREATE OR REPLACE FUNCTION add_logical() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN UPDATE store_totals SET logical = logical + NEW.logical WHERE id = 1 + (abs(pg_backend_pid()) % 64); RETURN NULL; END $$;
",
    );
    let source = frozen::source_v7(context.acquisition);
    let columns = frozen::columns_v7(context.acquisition, context.upgraded);
    record(context, 7, &source, &columns)
}

/// Which step 7 -> 8 variant message 1 read, with whether the Store has the
/// acquisition tables and whether its columns are in an upgraded Store's
/// order.
pub(crate) fn variant_7(check: &Check) -> Option<(&'static str, bool, bool)> {
    if check.meta_version != 7 || check.policy_version != Some(7) {
        return None;
    }
    let acquisition = [true, false]
        .into_iter()
        .find(|&a| check.source_sha256 == frozen::sha256_hex(&frozen::source_v7(a)))?;
    if check.recorded_definition != check.live_definition
        || !check.attempt_index
        || check.gc_ops != 0
        || check.version_checks != 2
    {
        return None;
    }
    [
        (false, frozen::VARIANTS_7[0]),
        (true, frozen::VARIANTS_7[1]),
    ]
    .into_iter()
    .find(|&(upgraded, _)| check.live_definition == frozen::columns_v7(acquisition, upgraded))
    .map(|(upgraded, variant)| (variant, acquisition, upgraded))
}

/// Step 7 -> 8 accepts the schema-7 Store message 1 read when
/// [`variant_7`] names it, or, in one chain from schema 6, the exact
/// schema-7 target step 6 -> 7 just wrote.
fn recognize_7(context: &mut Context) -> Result<Option<&'static str>, UpgradeError> {
    if context.version != 7 {
        return Ok(None);
    }
    if context.check.meta_version == 6 {
        let variant = match context.upgraded {
            true => frozen::VARIANTS_7[1],
            false => frozen::VARIANTS_7[0],
        };
        return Ok(Some(variant));
    }
    Ok(
        variant_7(&context.check).map(|(variant, acquisition, upgraded)| {
            context.acquisition = acquisition;
            context.upgraded = upgraded;
            variant
        }),
    )
}

/// Step 7 -> 8's statement (#1417): drops `object_location_prefix`, which
/// step 6 -> 7's unique `object_location_object_id` key made redundant;
/// every id lookup goes through that key. It runs inside message 2, under
/// its locks, in one transaction with the version record.
fn apply_7(context: &mut Context) -> Result<(), UpgradeError> {
    context
        .text
        .push_str("DROP INDEX IF EXISTS object_location_prefix;\n");
    let source = frozen::source_v8(context.acquisition);
    let columns = frozen::columns_v8(context.acquisition, context.upgraded);
    record(context, 8, &source, &columns)
}

/// The version record every step ends with: `history_meta` (version,
/// `source`, `columns` and the next incarnation) and `store_policy` at
/// version `to`. Each version CHECK is dropped before its row is updated
/// and added after, since adding `CHECK (schema_version = <to>)` validates
/// the existing row.
fn record(context: &mut Context, to: i64, source: &str, columns: &str) -> Result<(), UpgradeError> {
    let (meta, meta_check) = VERSION_CHECKS[0];
    let (policy, policy_check) = VERSION_CHECKS[1];
    context.text.push_str(&format!(
        "ALTER TABLE {meta} DROP CONSTRAINT {meta_check};\n\
         UPDATE {meta} SET schema_version = {to}, schema_source = {}, schema_definition = {}, \
         catalog_incarnation = catalog_incarnation + 1 WHERE id = 1;\n\
         ALTER TABLE {meta} ADD CONSTRAINT {meta_check} CHECK (schema_version = {to});\n\
         ALTER TABLE {policy} DROP CONSTRAINT {policy_check};\n\
         UPDATE {policy} SET schema_version = {to} WHERE id = 1;\n\
         ALTER TABLE {policy} ADD CONSTRAINT {policy_check} CHECK (schema_version = {to});\n",
        literal(source)?,
        literal(columns)?
    ));
    context.version = to;
    Ok(())
}

/// A dollar-quoted literal of `text` under a tag the text cannot hold.
pub(crate) fn literal(text: &str) -> Result<String, UpgradeError> {
    const TAG: &str = "$layerfs_upgrade$";
    match text.contains(TAG) {
        true => Err(UpgradeError::Failed(
            "a frozen text holds the quoting tag".to_owned(),
        )),
        false => Ok(format!("{TAG}{text}{TAG}")),
    }
}
