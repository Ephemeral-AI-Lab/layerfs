//! The SQLite upgrade's checks before COMMIT (#804 §7): unchanged content,
//! the exact schema, the open-time validation and the touched pages.
use super::frozen::{self, Row};
use super::step::error;
use crate::backend::sqlite::compact::verify::{file_heads_digest, TUPLE_SQL};
use crate::backend::sqlite::schema;
use crate::upgrade::UpgradeError;
use crate::{SqliteAcquisitionSchema, SqlitePackLayout};
use rusqlite::types::Value;
use rusqlite::Connection;

/// What must not change: the Commit tuple (compaction's first-statement
/// tuple), the live-heads digest and the Commit count; and the page counts
/// the touched-pages check compares.
#[derive(Debug, PartialEq)]
pub(crate) struct Values {
    tuple: Vec<Value>,
    heads: [u8; 32],
    commits: i64,
    pages: i64,
    free: i64,
}

/// The values of the transaction now.
pub(crate) fn values(connection: &Connection) -> Result<Values, UpgradeError> {
    let tuple = connection
        .query_row(TUPLE_SQL, [], |row| {
            (0..11)
                .map(|i| row.get::<_, Value>(i))
                .collect::<Result<Vec<_>, _>>()
        })
        .map_err(|e| error(e, "reading the Commit tuple"))?;
    let heads = file_heads_digest(connection)
        .map_err(|e| UpgradeError::Failed(format!("reading the heads digest: {e:?}")))?;
    let one = |sql: &str| {
        connection
            .query_row(sql, [], |r| r.get::<_, i64>(0))
            .map_err(|e| error(e, sql))
    };
    Ok(Values {
        tuple,
        heads,
        commits: one("SELECT count(*) FROM \"commit\"")?,
        pages: one("PRAGMA page_count")?,
        free: one("PRAGMA freelist_count")?,
    })
}

/// The live `sqlite_schema` rows (`gc_intent` read beside them).
pub(crate) fn rows(connection: &Connection) -> Result<Vec<Row>, UpgradeError> {
    frozen::rows(connection).map_err(|e| error(e, "reading the schema"))
}

/// Refuses `Busy` while any `gc_intent` row is live or uncertain: an
/// old-build mount or other GC op still names this Store (§5.1 step 3).
/// First, every row this process can prove dead is settled (#300): the same
/// judgment admission would give the row now (an owner of another boot of
/// this machine, a vanished or reused pid in this namespace), reused from
/// the GC admission, needs no Store read beyond the row itself, and the
/// deletes go away with this transaction's COMMIT — or roll back with the
/// refusal. An uncertain row is never settled by an observer, even when
/// dead: the owning call (or an operator's `gc_release`) clears it. A row
/// this build cannot read is never judged: it holds the Store like a live
/// one, and the refusal names it. Answers the number of rows settled.
pub(crate) fn settle_dead_intents(connection: &Connection) -> Result<usize, UpgradeError> {
    let has_gc_intent: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema \
             WHERE type='table' AND name='gc_intent')",
            [],
            |row| row.get(0),
        )
        .map_err(|e| error(e, "checking gc_intent"))?;
    // Some schema-v2 development sources predate the GC tables. Frozen-source
    // recognition refuses them Unsupported; a missing table is not a failed GC read.
    if !has_gc_intent {
        return Ok(0);
    }
    let owners = crate::gc::admission::intents::OwnerView::now();
    let mut place = crate::gc::admission::place::PlaceView::supplied();
    let mut settled = 0;
    let mut remaining = 0;
    let mut unreadable = Vec::new();
    for intent in live_intents(connection)? {
        let intent = match intent {
            Ok(intent) => intent,
            Err(why) => {
                remaining += 1;
                unreadable.push(why);
                continue;
            }
        };
        let settleable = place
            .settleable(&intent, false, &owners)
            .map_err(|e| UpgradeError::Failed(format!("judging gc_intent: {e:?}")))?;
        if !settleable {
            remaining += 1;
            continue;
        }
        settled += connection
            .execute(
                "DELETE FROM gc_intent WHERE op_id = ?1 AND state <> 'done'",
                [intent.op_id.as_slice()],
            )
            .map_err(|e| error(e, "settling a provably dead gc_intent row"))?;
    }
    if remaining == 0 {
        return Ok(settled);
    }
    let unread = match unreadable.len() {
        0 => String::new(),
        n => {
            let named = unreadable.iter().take(UNREADABLE_NAMED);
            let more = match n.saturating_sub(UNREADABLE_NAMED) {
                0 => String::new(),
                rest => format!("; and {rest} more"),
            };
            let named = named.map(String::as_str).collect::<Vec<_>>().join("; ");
            format!(" ({n} of them this build cannot read: {named}{more})")
        }
    };
    Err(UpgradeError::Busy(format!(
        "this Store has {remaining} live or uncertain {} that nothing in this process \
         proves dead{unread}. This build does not open the Store before its \
         upgrade: release them with the build that wrote it, then upgrade again. An \
         owner that still runs releases its own row when it ends; for a Branch's or \
         project's row whose owner is gone, `store repair-mount-holders` `settle` and \
         then `release` it (settle alone only marks it uncertain, which still holds \
         the Store); a Store-scope row is cleared at the engine with \
         `gc_mark_uncertain`, then `gc_release`",
        intent_rows(remaining)
    )))
}

/// How many unreadable rows the refusal names; the rest are counted.
const UNREADABLE_NAMED: usize = 3;

/// `gc_intent row` or `gc_intent rows`, for `n` rows.
pub(crate) fn intent_rows(n: usize) -> &'static str {
    match n {
        1 => "gc_intent row",
        _ => "gc_intent rows",
    }
}

/// The live or uncertain `gc_intent` rows, each decoded by the admission's
/// own row decoder, or why it could not be: the row's op and the decoder's
/// refusal.
fn live_intents(
    connection: &Connection,
) -> Result<Vec<Result<layerfs_history::GcIntent, String>>, UpgradeError> {
    let mut statement = connection
        .prepare(
            "SELECT op_id, kind, scope_kind, scope_id, workspace, sandbox, machine, project, branch,
                    owner_runtime, owner_boot, state, uncertain, phase, evidence
             FROM gc_intent WHERE state <> 'done' OR uncertain <> 0",
        )
        .map_err(|e| error(e, "reading gc_intent"))?;
    let mut rows = statement
        .query([])
        .map_err(|e| error(e, "reading gc_intent"))?;
    let mut intents = Vec::new();
    while let Some(row) = rows.next().map_err(|e| error(e, "reading gc_intent"))? {
        let op = match row.get_ref(0) {
            Ok(rusqlite::types::ValueRef::Blob(bytes)) => crate::gc::admission::intents::hex(bytes),
            _ => "?".to_owned(),
        };
        let intent = crate::backend::sqlite::session::rows::record(row, 15)
            .map_err(|e| format!("op {op}: {e:?}"))
            .and_then(|record| {
                crate::gc::admission::intents::intent_row(&record)
                    .map_err(|e| format!("op {op}: {e:?}"))
            });
        intents.push(intent);
    }
    Ok(intents)
}

/// §7 on the open transaction: `before` taken in `check`, `expected` the
/// frozen target rows for the recognized variant, `user_version` the new one.
pub(crate) fn verify(
    connection: &Connection,
    before: &Values,
    expected: &[Row],
    user_version: i64,
) -> Result<(), UpgradeError> {
    let failed = |check: &str| Err(UpgradeError::Failed(format!("verify: {check}")));
    let after = values(connection)?;
    if after.tuple != before.tuple {
        return failed("the Commit tuple changed");
    }
    if after.heads != before.heads {
        return failed("the heads digest changed");
    }
    if after.commits != before.commits {
        return failed("the Commit count changed");
    }
    let live = rows(connection)?;
    if live != expected {
        return failed("the live schema is not the frozen target definition");
    }
    open_validation(connection, &live, user_version)?;
    for table in ["sqlite_schema", "history_meta", "store_policy"] {
        let answer: String = connection
            .query_row(&format!("PRAGMA quick_check({table})"), [], |r| r.get(0))
            .map_err(|e| error(e, "quick_check"))?;
        if answer != "ok" {
            return failed(&format!("quick_check({table}): {answer}"));
        }
    }
    // Nothing is freed or moved: the index and the rewritten rows only add
    // pages, so the file grows or stays and every used page stays used.
    if after.pages < before.pages || after.pages - after.free < before.pages - before.free {
        return failed("page_count/freelist_count shrank");
    }
    Ok(())
}

/// The checks a current build's open makes (`schema::check` and the
/// `history_meta` comparison of `Session::validate`), on this transaction.
fn open_validation(
    connection: &Connection,
    live: &[Row],
    user_version: i64,
) -> Result<(), UpgradeError> {
    let failed = |check: &str| {
        Err(UpgradeError::Failed(format!(
            "verify: open validation: {check}"
        )))
    };
    let selection = selection(user_version);
    let work = frozen::work();
    if schema::check(connection, &work, selection).is_err() {
        return failed("header or table set");
    }
    let (identity, version, source, definition, incarnation): (i64, i64, String, String, i64) =
        connection
            .query_row(
                "SELECT identity_format,schema_version,schema_source,schema_definition,\
                 catalog_incarnation FROM history_meta WHERE id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .map_err(|e| error(e, "reading history_meta"))?;
    let policy: (i64, i64) = connection
        .query_row(
            "SELECT schema_version,length(trace_salt) FROM store_policy WHERE id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|e| error(e, "reading store_policy"))?;
    if identity != 3 || version != user_version || incarnation <= 0 {
        return failed("history_meta identity, version or incarnation");
    }
    if source != schema::source(selection) {
        return failed("the recorded source is not this build's");
    }
    if definition != frozen::definition(live) {
        return failed("the recorded definition is not the live one");
    }
    if policy != (user_version, 32) {
        return failed("store_policy version or trace salt");
    }
    Ok(())
}

/// The engine selection of a schema-3 or 4 `user_version`.
pub(crate) fn selection(user_version: i64) -> (SqlitePackLayout, SqliteAcquisitionSchema) {
    let (acquisition, layout) = frozen::selection(user_version);
    let layout = match layout {
        0 => SqlitePackLayout::Monolithic,
        1 => SqlitePackLayout::GroupRows,
        _ => SqlitePackLayout::GroupRowsIndexed,
    };
    let acquisition = match acquisition {
        true => SqliteAcquisitionSchema::Tables,
        false => SqliteAcquisitionSchema::Absent,
    };
    (layout, acquisition)
}
