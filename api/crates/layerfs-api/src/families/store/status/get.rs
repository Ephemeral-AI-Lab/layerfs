//! `store.get`: a Store's record and state, from the home's records; with
//! `--with live`, read where the Store lives (with a sqlite Store's
//! retained done audit, `gc_audit`, which left the doctor:
//! layerfs-project#227 §5); with `--with stats`, its
//! counters; with `--with format`, its format, read without opening it
//! (#804).
use crate::dispatch::table::Kind::Name;
use crate::dispatch::table::{a, call, Call};
use crate::dispatch::{Context, Form, Part, Section};
use layerfs_home::names::StoreName;
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::admin::status::get::With;

/// One `backups` row: `{bucket}`, and in the long form what the link holds.
const BACKUP: Form = Form::of(
    &["bucket"],
    &[],
    &[
        "bucket",
        "file",
        "sha256",
        "heads_sha256",
        "last",
        "attempt",
    ],
);

/// A reach: the last one seen, from this computer (`reach`) or from an
/// attached machine (a `machines` row's).
const REACH: Form = Form::of(
    &["at", "ok"],
    &["latency_ms", "server_version", "error"],
    &["at", "ok", "latency_ms", "server_version", "error"],
);

/// One `machines` row of a PostgreSQL Store: a machine attached to it, the
/// word of its last reach (`ok`, `failed`, null) and, in the long form, the
/// reach itself.
const MACHINE: Form = Form::of(&["machine"], &["reached"], &["machine", "reached", "reach"])
    .parts(&[("reach", Part::Rows(&REACH))]);

/// One `leftovers` row: `{ kind, on }`, and in the long form `{ kind, on, by, at, size, project, copy }`.
const LEFTOVER: Form = Form::of(
    &["kind", "on"],
    &["by", "at", "size", "project", "copy"],
    &["kind", "on", "by", "at", "size", "project", "copy"],
);

/// The keys of the `live` section.
const LIVE_KEYS: [&str; 6] = [
    "holders",
    "phases",
    "behind",
    "server_version",
    "latency_ms",
    "gc_audit",
];

/// The `gc_audit` page of the `live` section: its rows and whether more
/// follow; the long form adds where the page starts and its size. An empty
/// first page says nothing, so a `live` section with nothing else to say
/// stays out of the short form (R4 F10).
const GC_AUDIT: Form = Form::of(
    &[],
    &["items", "has_more"],
    &["items", "page", "limit", "has_more"],
);

/// The `live` section: every key only when it is news.
const LIVE: Form =
    Form::of(&[], &LIVE_KEYS, &LIVE_KEYS).parts(&[("gc_audit", Part::Rows(&GC_AUDIT))]);

/// The rows inside a Store's answer.
const PARTS: &[(&str, Part)] = &[
    ("projects", Part::Scalars("project")),
    ("reach", Part::Rows(&REACH)),
    ("machines", Part::Rows(&MACHINE)),
    ("backups", Part::Rows(&BACKUP)),
    ("leftovers", Part::Rows(&LEFTOVER)),
];

/// The rows inside a `store.list` item: its `machines` are names.
pub(super) const ITEM_PARTS: &[(&str, Part)] = &[
    ("projects", Part::Scalars("project")),
    ("reach", Part::Rows(&REACH)),
    ("machines", Part::Scalars("machine")),
    ("backups", Part::Rows(&BACKUP)),
];

/// Its answer: `engine` and `state` always, with the state's companion.
const FORM: Form = Form::of(
    &["engine", "state"],
    &[
        "machine",
        "url",
        "user",
        "machines",
        "projects",
        "projects_count",
        "backups",
        "op",
        "blocked_by",
        "reason",
        "fix",
        "observed_at",
        "last_op",
        "leftovers",
        "leftover_bytes",
    ],
    &[
        "engine",
        "state",
        "machine",
        "url",
        "user",
        "password_saved",
        "password_changed_at",
        "binding",
        "reach",
        "machines",
        "projects",
        "projects_count",
        "backups",
        "op",
        "blocked_by",
        "reason",
        "fix",
        "observed_at",
        "store",
        "profile",
        "synchronous_commit",
        "sqlite_version",
        "created_at",
        "last_transfer",
        "last_op",
        "leftovers",
        "leftover_bytes",
    ],
)
.parts(PARTS)
.short_when(&[crate::dispatch::answer::form::OBSERVED]);

/// Its table entry.
pub(crate) const CALL: Call = call(
    "store",
    "get",
    &[a("store", Name)],
    &[],
    "a Store's record and state",
    run,
)
.reads()
.form(&FORM)
.with(&[
    Section::own("live", &LIVE_KEYS).shaped(&LIVE),
    Section::own(
        "stats",
        &[
            "size",
            "logical_bytes",
            "canonical_bytes",
            "stored_bytes",
            "metadata_bytes",
            "file_bytes",
            "reusable_bytes",
            "dedupe",
            "compression",
            "init",
        ],
    ),
    Section::own("format", &["version", "latest", "status", "fix"]),
]);

/// Runs `store.get`: the Store is read only for the sections asked for.
fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let store = StoreName::parse(args.get_text("store").unwrap_or(""))?;
    let with = With {
        live: context.with("live"),
        stats: context.with("stats"),
        format: context.with("format"),
    };
    let (home, events) = context.parts();
    let reads = layerfs_sandbox::users::reads();
    let answer = layerfs_store::admin::status::get::get(home, events, store.as_str(), with, reads)?;
    if !with.live {
        return Ok(answer);
    }
    use layerfs_home::disk::with_field;
    let audit = layerfs_inspect::store_gc_audit(home, store.as_str());
    let section = answer.get("live").cloned().unwrap_or_default();
    Ok(with_field(
        answer,
        "live",
        with_field(section, "gc_audit", audit),
    ))
}
