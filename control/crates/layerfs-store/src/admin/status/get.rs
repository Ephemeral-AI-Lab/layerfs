//! `store.get` and each `store.list` item (call surface 2.0): a Store's
//! record and its records-only state ([`crate::admin::status::state::recorded`]), with no
//! probe. `--with live` reads the Store where it lives ([`crate::live`]);
//! `--with stats` opens it for its counters ([`crate::stats`]); `--with
//! format` reads its format without opening it ([`crate::admin::status::formats`], #804).
//!
//! The answer is one full map, the long form's keys: the dispatcher makes
//! the short form from it. A sqlite Store answers `machine`, `profile` and
//! `sqlite_version`; a PostgreSQL Store `url`, `user`, `password_saved`,
//! `password_changed_at`, `binding`, `synchronous_commit`, `reach` (this
//! computer's last) and `machines` (the attached machines: rows with
//! their reach in `store.get`, names in a `store.list` item); the other
//! engine's keys are null. The password is never answered.
use crate::admin::record::intent;
use crate::admin::record::leftovers::retired;
use crate::admin::record::store::{StoreRecord, StoreRef};
use crate::admin::status::state;
use crate::backup::copy::link::StoreLink;
use layerfs_home::disk::paths;
use layerfs_home::record::observed;
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::{failed, Outcome};
use layerfs_home::reply::state::State;
use layerfs_home::reply::time;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// What `store.get` was asked to read beyond the records.
#[derive(Clone, Copy, Debug, Default)]
pub struct With {
    /// `--with live`: the Store where it lives.
    pub live: bool,
    /// `--with stats`: its counters, opening it.
    pub stats: bool,
    /// `--with format`: its format, read without opening it (#804).
    pub format: bool,
}

/// `ms` since 1970 as an answer's time, null when unknown.
pub(crate) fn at(ms: Option<i64>) -> SdkValue {
    ms.map_or(SdkValue::Null, |ms| SdkValue::Text(time::iso(ms)))
}

/// Bytes as answers show them: lowercase hex text.
pub(crate) fn hex_text(bytes: &[u8]) -> SdkValue {
    SdkValue::text(layerfs_protocol::sdk::hex(bytes))
}

/// A digest as answers show it: hex text, whether the record holds text
/// or bytes; null when absent.
pub(crate) fn hex_of(value: Option<&SdkValue>) -> SdkValue {
    match value {
        Some(SdkValue::Text(text)) => SdkValue::text(text),
        Some(SdkValue::Bytes(bytes)) => hex_text(bytes),
        _ => SdkValue::Null,
    }
}

/// One `backups` row: `{ bucket, file, sha256, heads_sha256, last, attempt }`.
/// `last` is the last transfer that worked (`{call, ended_at, size}`) and
/// `attempt` the last one that did not (`{call, ended_at, error}`), from
/// the link's `attempt` field ([`ATTEMPT`]) once one is written.
fn backup_row(bucket: &str, link: &StoreLink) -> SdkValue {
    let fields = link.to_record();
    let last = fields.get("last");
    let last = last.map_or(SdkValue::Null, |last| {
        SdkValue::map([
            ("call", last.get("op").cloned().unwrap_or_default()),
            ("ended_at", at(last.get_int("at"))),
            ("size", last.get("bytes").cloned().unwrap_or_default()),
        ])
    });
    let attempt = fields
        .get(ATTEMPT)
        .filter(|value| **value != SdkValue::Null);
    let attempt = attempt.map_or(SdkValue::Null, |tried| {
        SdkValue::map([
            ("call", tried.get("call").cloned().unwrap_or_default()),
            ("ended_at", at(tried.get_int("at"))),
            ("error", tried.get("error").cloned().unwrap_or_default()),
        ])
    });
    SdkValue::map([
        ("bucket", SdkValue::text(bucket)),
        ("file", SdkValue::opt_text(link.file())),
        ("sha256", hex_of(last_field(fields, "sha256"))),
        ("heads_sha256", SdkValue::opt_text(link.heads())),
        ("last", last),
        ("attempt", attempt),
    ])
}

fn last_field<'a>(fields: &'a SdkValue, name: &str) -> Option<&'a SdkValue> {
    fields.get("last").and_then(|last| last.get(name))
}

/// The field of a Store's link to a bucket (`backups.<bucket>.attempt`)
/// that holds the last transfer that did not work: `{ call, at, error }`.
/// The backup package writes it when a backup or restore fails; a live
/// read never does (R4: it writes no dead `op` and no `attempt`). When the
/// owner is gone, the next call that takes the Store's record for an
/// operation settles the dead `op` into `last_op`; it writes the `attempt`
/// only when the dead `op` can name one — a `backup.create` past `check`
/// (or uncertain) with the bucket's link, or a `backup.restore` not
/// installed — while a create stopped at `check` with a known outcome
/// settles into `last_op` alone.
pub const ATTEMPT: &str = "attempt";

/// The record's `last_transfer` as answers show it: `{ call, from, to,
/// ended_at, size, sha256, heads_sha256, retired }`.
fn last_transfer(record: &StoreRecord) -> SdkValue {
    let Some(last) = record.field("last_transfer") else {
        return SdkValue::Null;
    };
    let copied = |name: &str| last.get(name).cloned().unwrap_or_default();
    SdkValue::map([
        (
            "call",
            last.get_text("call")
                .map_or(SdkValue::Null, |call| SdkValue::text(intent::word(call))),
        ),
        ("from", copied("from")),
        ("to", copied("to")),
        ("ended_at", at(last.get_int("at"))),
        ("size", copied("bytes")),
        ("sha256", hex_of(last.get("sha256"))),
        ("heads_sha256", hex_of(last.get("heads"))),
        ("retired", retired(record, last)),
    ])
}

/// The record's `last_op` as `store.get` shows it: `{ name, phase, at, outcome }`.
fn last_op(record: &StoreRecord) -> SdkValue {
    let Some(last) = record.field(crate::admin::record::store::LAST_OP) else {
        return SdkValue::Null;
    };
    let at_value = match last.get("at") {
        Some(SdkValue::Text(text)) => SdkValue::text(text),
        _ => at(last.get_int("at")),
    };
    SdkValue::map([
        ("name", last.get("name").cloned().unwrap_or_default()),
        ("phase", last.get("phase").cloned().unwrap_or_default()),
        ("at", at_value),
        ("outcome", last.get("outcome").cloned().unwrap_or_default()),
    ])
}

/// The record's visible `leftovers` rows `{ kind, on, by, at, size, project,
/// copy }` and their summed `leftover_bytes` (null when no size is known),
/// as `store.get` and the doctor's `store.leftovers` show them (one name,
/// stopfix G3). A size is the entry's own, else for a `store_copy` that of
/// the move that left it (`last_transfer.bytes`), else, on a machine whose
/// calls run in this process, the file's ([`local_size`]).
pub fn leftovers_shown(home: &Path, record: &StoreRecord) -> (SdkValue, SdkValue) {
    let mut total_bytes: Option<i64> = None;
    let last = record.field("last_transfer");
    let rows = crate::admin::record::leftovers::visible(record)
        .into_iter()
        .map(|mut item| {
            item.bytes = (item.bytes)
                .or_else(|| moved(last, &item.kind, &item.on, item.by.as_deref()))
                .or_else(|| local_size(home, record, &item.kind, &item.on));
            if let Some(bytes) = item.bytes {
                total_bytes = Some(total_bytes.unwrap_or(0).saturating_add(bytes));
            }
            SdkValue::map([
                ("kind", SdkValue::text(&item.kind)),
                ("on", SdkValue::text(&item.on)),
                ("by", SdkValue::opt_text(item.by.as_deref())),
                ("at", at(item.at)),
                ("size", item.bytes.map_or(SdkValue::Null, SdkValue::Int)),
                ("project", SdkValue::opt_text(item.project.as_deref())),
                ("copy", SdkValue::opt_text(item.copy.as_deref())),
            ])
        })
        .collect();
    (
        SdkValue::List(rows),
        total_bytes.map_or(SdkValue::Null, SdkValue::Int),
    )
}

/// The bytes the move recorded in `last` (`last_transfer`) moved, for the
/// `store_copy` it left on machine `on`, its source.
fn moved(last: Option<&SdkValue>, kind: &str, on: &str, by: Option<&str>) -> Option<i64> {
    let last = last.filter(|last| {
        kind == "store_copy"
            && last.get_text("from") == Some(on)
            && last.get_text("by").is_none_or(|id| Some(id) == by)
    })?;
    last.get_int("bytes")
}

/// The size of a `partial` (`store.sqlite.incoming`) or `store_copy`
/// (`store.sqlite`) leftover on machine `on`, read from the file when `on`
/// runs its calls in this process and the record does not place the Store
/// there (where `store.sqlite` is the Store itself); None otherwise.
fn local_size(home: &Path, record: &StoreRecord, kind: &str, on: &str) -> Option<i64> {
    let file = paths::store_file(home, record.name());
    let path = match kind {
        "partial" => file.with_file_name("store.sqlite.incoming"),
        "store_copy" if record.machine().ok().as_deref() != Some(on) => file,
        _ => return None,
    };
    if !layerfs_machine::runs_here(home, on).unwrap_or(false) {
        return None;
    }
    let meta = std::fs::metadata(path).ok()?;
    i64::try_from(meta.len()).ok()
}

/// The names of Store `store`'s projects, sorted.
pub fn project_names(home: &Path, store: &str) -> Result<Vec<String>> {
    paths::names(&paths::store_dir(home, store).join("project")).map_err(failed)
}

/// Store `record` as `store.get` and a `store.list` item answer it, in
/// `state`: every long-form key. `observed_at` is the state's own when it
/// is `unknown`, else when the Store was last read live (`observed`).
/// `rows` answers a PostgreSQL Store's `machines` as rows (`store.get`),
/// else as names (a `store.list` item). A PostgreSQL Store's `binding` is
/// the first 8 bytes of its id as 16 hex, the open-Store cache's key (spec
/// v23 V23-5).
pub fn summary(
    home: &Path,
    record: &StoreRecord,
    state: &State,
    observed: Option<i64>,
    rows: bool,
) -> Result<SdkValue> {
    let store = record.name();
    let projects = project_names(home, store)?;
    let (shown, shown_count) = layerfs_home::reply::values::shown_names(&projects);
    let (engine, sqlite) = match record.store_ref() {
        Ok(StoreRef::Postgres { .. }) => ("postgresql", false),
        Ok(StoreRef::Sqlite { .. }) => ("sqlite", true),
        // a kind this build does not read: its own word, as recorded
        Err(_) => (record.text("kind").unwrap_or("unknown"), false),
    };
    let only = |yes: bool, value: SdkValue| if yes { value } else { SdkValue::Null };
    let postgresql = engine == "postgresql";
    let pg_text = |key: &str| only(postgresql, SdkValue::opt_text(record.text(key)));
    // a URL that may hold a login is never shown
    let url = record
        .text("url")
        .map(crate::backend::postgresql::connect::shown);
    let (saved, changed) = match postgresql {
        true => crate::backend::postgresql::connect::password_changed(record),
        false => (false, SdkValue::Null),
    };
    let links = record.links();
    let backups = links.iter().map(|(bucket, link)| backup_row(bucket, link));
    let mut fields: Vec<(&str, SdkValue)> = vec![
        ("store", SdkValue::text(store)),
        ("engine", SdkValue::text(engine)),
    ];
    fields.extend(state.fields());
    if !matches!(state, State::Unknown { .. }) {
        fields.push(("observed_at", at(observed)));
    }
    fields.extend([
        // a sqlite Store's machine; null for a PostgreSQL Store
        ("machine", SdkValue::opt_text(state::placed(record))),
        ("url", only(postgresql, SdkValue::opt_text(url))),
        ("user", pg_text("user")),
        ("password_saved", only(postgresql, SdkValue::Bool(saved))),
        ("password_changed_at", changed),
        (
            "binding",
            only(
                postgresql,
                record
                    .binding()
                    .map_or(SdkValue::Null, |id| hex_text(&id[..id.len().min(8)])),
            ),
        ),
        (
            "reach",
            only(
                postgresql,
                crate::backend::postgresql::connect::reach(record),
            ),
        ),
        (
            "machines",
            only(
                postgresql,
                crate::backend::postgresql::connect::machines(record, rows),
            ),
        ),
        ("projects", shown),
        ("projects_count", shown_count),
        ("backups", SdkValue::List(backups.collect())),
        (
            "profile",
            only(
                sqlite,
                SdkValue::opt_text(crate::admin::record::store::profile(record)),
            ),
        ),
        ("synchronous_commit", pg_text("synchronous_commit")),
        (
            "sqlite_version",
            only(sqlite, SdkValue::opt_text(record.text("sqlite"))),
        ),
        ("created_at", at(record.to_record().get_int("created"))),
        ("last_transfer", last_transfer(record)),
    ]);
    Ok(layerfs_home::reply::values::map_of(fields))
}

/// `store.get(store)`: the Store's record and its records-only state. With
/// `live`, the state, its companion and `observed_at` come from a read of
/// the Store where it lives, and the `live` section holds what that read
/// found; with `stats`, the `stats` section holds its counters; with
/// `format`, the `format` section holds its format ([`crate::admin::status::formats`]).
pub fn get(
    home: &Path,
    events: &mut Events<'_>,
    store: &str,
    with: With,
    machines: state::Machines,
) -> Outcome {
    let record = StoreRecord::of(home, store)?;
    let (record, state, observed, live) = match with.live {
        true => {
            let seen = crate::admin::status::live::read(home, record, machines)?;
            (seen.record, seen.state, seen.observed, Some(seen.section))
        }
        false => {
            let state = state::recorded(home, &record, machines)?;
            (
                record,
                state,
                observed::read(&paths::store_record(home, store)),
                None,
            )
        }
    };
    let mut answer = summary(home, &record, &state, observed, true)?;
    if let SdkValue::Map(fields) = &mut answer {
        let (leftovers, leftover_bytes) = leftovers_shown(home, &record);
        fields.push(("last_op".to_owned(), last_op(&record)));
        fields.push(("leftovers".to_owned(), leftovers));
        fields.push(("leftover_bytes".to_owned(), leftover_bytes));
        if let Some(live) = live {
            fields.push(("live".to_owned(), live));
        }
        if with.stats {
            fields.push((
                "stats".to_owned(),
                crate::admin::status::stats::stats(home, events, &record)?,
            ));
        }
        if with.format {
            let format = crate::admin::status::formats::of(home, &record, &mut Vec::new());
            fields.push(("format".to_owned(), format));
        }
    }
    Ok(answer)
}
