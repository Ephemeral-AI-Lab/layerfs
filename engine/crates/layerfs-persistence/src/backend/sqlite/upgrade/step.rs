//! The SQLite chain (#804 §4, §5.1 step 4): step 2 -> 3 adds
//! `commit.attempt` and its partial unique index `commit_attempt`, step
//! 3 -> 4 adds `commit.author` (#1104), both purely additive, and step
//! 4 -> 5 renames it to `caller` in place; every step keeps acquisition
//! and layout.
use super::frozen::{self, Row};
use crate::upgrade::{Step, UpgradeError};
use rusqlite::Connection;
use std::sync::atomic::{AtomicBool, Ordering};

/// Env naming the Unix socket a reached failpoint reports to before it
/// blocks until the harness kills the process (as compaction's gate).
pub(crate) const CRASH_GATE_ENV: &str = "LAYERFS_UPGRADE_CRASH_GATE";

/// The open transaction every step works on.
pub(crate) struct Context<'c> {
    pub(crate) connection: &'c Connection,
    /// The `user_version` the transaction holds now.
    pub(crate) user_version: i64,
    /// The variant the last recognition found (`"d"`, `"d-appended"`, `"3"`,
    /// `"3-upgraded"`).
    pub(crate) form: Option<&'static str>,
    statements: u32,
    failpoint: Option<u32>,
    cancel: &'c AtomicBool,
}

impl<'c> Context<'c> {
    pub(crate) fn new(
        connection: &'c Connection,
        user_version: i64,
        failpoint: Option<u32>,
        cancel: &'c AtomicBool,
    ) -> Self {
        Self {
            connection,
            user_version,
            form: None,
            statements: 0,
            failpoint,
            cancel,
        }
    }

    /// Runs one writing statement, counted for the failpoint; refused
    /// `Stopped` before it starts once a stop is asked. Returns the
    /// rows it changed.
    pub(crate) fn exec(&mut self, sql: &str) -> Result<u64, UpgradeError> {
        self.cancelled()?;
        self.exec_past_cancel(sql)
    }

    /// [`Self::exec`] without the cancel check: the `COMMIT`, once the
    /// `commit` phase has started and cancel is no longer read.
    pub(crate) fn exec_past_cancel(&mut self, sql: &str) -> Result<u64, UpgradeError> {
        self.connection
            .execute_batch(sql)
            .map_err(|e| error(e, sql))?;
        self.statements += 1;
        if self.failpoint == Some(self.statements) {
            return Err(stop(self.statements));
        }
        Ok(self.connection.changes())
    }

    /// `Stopped` once a stop is asked.
    pub(crate) fn cancelled(&self) -> Result<(), UpgradeError> {
        match self.cancel.load(Ordering::SeqCst) {
            true => Err(UpgradeError::Stopped),
            false => Ok(()),
        }
    }

    fn rows(&self) -> Result<Vec<Row>, UpgradeError> {
        frozen::rows(self.connection).map_err(|e| error(e, "reading the schema"))
    }
}

/// A rusqlite failure in words; an interrupted statement is a stop.
pub(crate) fn error(e: rusqlite::Error, what: &str) -> UpgradeError {
    match e.sqlite_error_code() {
        Some(rusqlite::ErrorCode::OperationInterrupted) => UpgradeError::Stopped,
        _ => UpgradeError::Failed(format!("{what}: {e}")),
    }
}

/// A reached test failpoint: with [`CRASH_GATE_ENV`] set it reports on that
/// socket with one line and blocks until the harness kills the process;
/// without it the run fails here and rolls back (the caller's failure path).
pub(crate) fn stop(statement: u32) -> UpgradeError {
    #[cfg(unix)]
    if let Some(gate) = std::env::var_os(CRASH_GATE_ENV) {
        use std::io::{Read, Write};
        if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(gate) {
            let _ = stream.write_all(b"R\n");
            let _ = stream.flush();
            // Never released: the harness SIGKILLs this process here.
            let mut release = [0u8; 1];
            let _ = stream.read(&mut release);
        }
    }
    UpgradeError::Failed(format!("failpoint {statement}"))
}

/// The SQLite chain, oldest first (rule 2). Schema 1 has no step (owner,
/// 2026-11-25), so the floor is 2.
pub(crate) fn steps<'c>() -> [Step<Context<'c>>; 3] {
    [
        Step {
            from: 2,
            to: 3,
            raw: &[(36, 56), (37, 57), (38, 58), (42, 62), (43, 63), (44, 64)],
            variants: &["d", "d-appended"],
            recognize: recognize_2,
            apply: apply_2,
        },
        Step {
            from: 3,
            to: 4,
            raw: &[(56, 76), (57, 77), (58, 78), (62, 82), (63, 83), (64, 84)],
            variants: &["3", "3-upgraded"],
            recognize: recognize_3,
            apply: apply_3,
        },
        Step {
            from: 4,
            to: 5,
            raw: &[
                (76, 96),
                (77, 97),
                (78, 98),
                (82, 102),
                (83, 103),
                (84, 104),
            ],
            variants: &["4", "4-upgraded"],
            recognize: recognize_4,
            apply: apply_4,
        },
    ]
}

/// The oldest SQLite format with a step path to the latest.
pub(crate) const FLOOR: i64 = 2;

/// Step 2 -> 3 accepts the Store exactly when it records source (d) for
/// its `user_version`, its recorded definition is its live one, and every
/// live row is the (d) row: variant `d` (every row as the frozen scripts
/// write it) or `d-appended` (the position columns the schema-2 open
/// migrations appended end their tables).
fn recognize_2(context: &mut Context<'_>) -> Result<Option<&'static str>, UpgradeError> {
    let user_version = context.user_version;
    if !matches!(user_version, 36..=38 | 42..=44) {
        return Ok(None);
    }
    let Some(live) = recorded_live(context, &frozen::source_v2(user_version))? else {
        return Ok(None);
    };
    let (fresh, migrated) =
        frozen::rows_v2(user_version).map_err(|e| error(e, "building the frozen schema"))?;
    context.form = frozen::recognize_rows(&live, &fresh, &migrated);
    Ok(context.form)
}

/// Step 3 -> 4 accepts the Store exactly when it records the schema-3
/// source for its `user_version`, its recorded definition is its live one,
/// and every live row is a fresh schema-3 Store's (variant `3`) or the row
/// step 2 -> 3 left from a schema-2 (d) Store of either form (variant
/// `3-upgraded`: `attempt` and, in the position-migrated form, the position
/// columns end their tables). In one chain from schema 2 this step sees what
/// step 2 -> 3 just wrote.
fn recognize_3(context: &mut Context<'_>) -> Result<Option<&'static str>, UpgradeError> {
    let user_version = context.user_version;
    if !matches!(user_version, 56..=58 | 62..=64) {
        return Ok(None);
    }
    let Some(live) = recorded_live(context, &frozen::source_v3(user_version))? else {
        return Ok(None);
    };
    context.form = frozen::recognize_v3(&live, user_version)
        .map_err(|e| error(e, "building the frozen schema"))?;
    Ok(context.form)
}

/// Step 4 -> 5 accepts the Store exactly when it records the schema-4
/// source for its `user_version`, its recorded definition is its live one,
/// and every live row is a fresh schema-4 Store's (variant `4`) or the rows
/// step 3 -> 4 left from either schema-3 form (variant `4-upgraded`). In one
/// chain from schema 2 or 3 this step sees what the step before it just
/// wrote, because `record` writes the live definition.
fn recognize_4(context: &mut Context<'_>) -> Result<Option<&'static str>, UpgradeError> {
    let user_version = context.user_version;
    if !matches!(user_version, 76..=78 | 82..=84) {
        return Ok(None);
    }
    let Some(live) = recorded_live(context, &frozen::source_v4(user_version))? else {
        return Ok(None);
    };
    context.form = frozen::recognize_v4(&live, user_version)
        .map_err(|e| error(e, "building the frozen schema"))?;
    Ok(context.form)
}

/// The live rows when the Store records `source` and its recorded
/// definition is its live one; `None` otherwise or with no `history_meta`
/// row.
fn recorded_live(context: &Context<'_>, source: &str) -> Result<Option<Vec<Row>>, UpgradeError> {
    let recorded: Option<(String, String)> = context
        .connection
        .query_row(
            "SELECT schema_source,schema_definition FROM history_meta WHERE id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            e => Err(error(e, "reading history_meta")),
        })?;
    let Some((recorded_source, recorded_definition)) = recorded else {
        return Ok(None);
    };
    let live = context.rows()?;
    if recorded_source != source || recorded_definition != frozen::definition(&live) {
        return Ok(None);
    }
    Ok(Some(live))
}

/// Step 2 -> 3's statements, in order (§5.1 step 4).
fn apply_2(context: &mut Context<'_>) -> Result<(), UpgradeError> {
    let new = context.user_version + 20;
    context.exec(frozen::ADD_ATTEMPT)?;
    context.exec(frozen::ATTEMPT_INDEX)?;
    record(context, &frozen::source_v3(new))
}

/// Step 3 -> 4's statements, in order (#1104): the author column, then the
/// same version record as step 2 -> 3.
fn apply_3(context: &mut Context<'_>) -> Result<(), UpgradeError> {
    let new = context.user_version + 20;
    context.exec(frozen::ADD_AUTHOR)?;
    record(context, &frozen::source_v4(new))
}

/// Step 4 -> 5's statements, in order: the rename (which rewrites every
/// `author` reference in the schema text, keeping its place and spacing),
/// then the same version record as the steps before it.
fn apply_4(context: &mut Context<'_>) -> Result<(), UpgradeError> {
    let new = context.user_version + 20;
    context.exec(frozen::RENAME_CALLER)?;
    record(context, &frozen::source_v5(new))
}

/// Brings the version CHECKs, `user_version`, `store_policy` and
/// `history_meta` (version, `source` and the live definition) from the
/// context's `user_version` to the next schema's (`+20`).
fn record(context: &mut Context<'_>, source: &str) -> Result<(), UpgradeError> {
    let old = context.user_version;
    let new = old + 20;
    context.exec("PRAGMA ignore_check_constraints=ON")?;
    context.exec("PRAGMA writable_schema=ON")?;
    for table in ["store_policy", "history_meta"] {
        let changed = context.exec(&format!(
            "UPDATE sqlite_schema SET sql=replace(sql,'CHECK(schema_version={old})',\
             'CHECK(schema_version={new})') WHERE type='table' AND name='{table}'"
        ))?;
        if changed != 1 {
            return Err(UpgradeError::Failed(format!(
                "rewriting the {table} version CHECK changed {changed} rows"
            )));
        }
    }
    context.exec("PRAGMA writable_schema=RESET")?;
    context.exec(&format!("PRAGMA user_version={new}"))?;
    if context.exec(&format!(
        "UPDATE store_policy SET schema_version={new} WHERE id=1"
    ))? != 1
    {
        return Err(UpgradeError::Failed("store_policy has no row".to_owned()));
    }
    let definition = frozen::definition(&context.rows()?);
    let changed = context.exec(&format!(
        "UPDATE history_meta SET schema_version={new},schema_source={},schema_definition={} \
         WHERE id=1",
        quote(source),
        quote(&definition)
    ))?;
    if changed != 1 {
        return Err(UpgradeError::Failed("history_meta has no row".to_owned()));
    }
    context.exec("PRAGMA ignore_check_constraints=OFF")?;
    context.user_version = new;
    Ok(())
}

/// A SQL string literal.
fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}
