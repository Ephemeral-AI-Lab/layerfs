//! #818 Init pins at 10k files (lane I owns this file with
//! `init_round_trips.rs`, which states the method): Namespace Init into a
//! new Store, on SQLite exactly as the #818 probe's `init.nested_10k` and
//! `init.flat_10k` cases, and on PostgreSQL. Two sizes above every
//! threshold: 10k files is past the shared locator cache
//! (`READ_OBJECT_LIMIT` = 4,096) and one batch of name hints (4,096).
//!
//! - `nested_10k`: 100 directories of 100 files;
//! - `flat_10k`: one directory of 10,000 files.
//!
//! PostgreSQL's cases have 4,200 files (`nested_4k`: 42 directories of 100;
//! `flat_4k`: one directory), past each of those thresholds too: most of a
//! case there is the walk that checks the logical bytes, a round trip or
//! more a file. What Init does past 10,000 files alike on both backends,
//! SQLite's cases hold.
//!
//! **Slack.** At 10k the baseline's statement and round-trip counts are not
//! exactly repeatable, while the 1k shapes are. Inferred cause (not yet
//! confirmed by a per-phase count): Init's own `logical_size` walk opens
//! every regular file's root, and once the roots no longer fit the locator
//! cache, which of them still hit depends on the order the parallel
//! construction workers finished in (the extra statements come with extra
//! returned rows, as locates do). Observed, one run each, at 056e920166 and
//! 3a904ac225: PostgreSQL nested 10,953 / 10,955 / 10,958 / 10,955 / 10,956
//! round trips, flat 31,039 / 31,041 / 31,040 / 31,044 / 31,042; SQLite
//! nested 12,164 / 12,168 / 12,163 / 12,166 / 12,172 statements, flat
//! 31,881 / 31,883 / 31,885 / 31,883 / 31,879. The pins (the 056e920166
//! probe rows) allow `SLACK` on round trips and statements; connects and
//! transactions are exact, and the logical bytes, canonical bytes and root
//! (fixed source times) repeat exactly on both backends.
//!
//! #818 I1 removed that walk (Init sums its logical bytes from the scan),
//! and with it the per-file locates: the pins are now exact (`SLACK` = 0).
//!
//! layerfs-project#544 took Init's working rows out of the Store. The rows
//! held each file's absolute path, so the counts moved with the length of the
//! temporary folder until #1384 fixed that length; now no path is sent.
//!
//! The two PostgreSQL cases run one after the other under the binary's
//! PostgreSQL turn.
use crate::rt;

use rt::{Backend, InitPin, Store};

/// Allowed difference on round trips and statements (see the module doc).
const SLACK: u64 = 0;

// The baseline rows in the comments are the 056e920166 probe rows
// (`receipts/056e920166/*.log`); the pins are after layerfs-project#544.

// SQLite: session `[0, 0, statements, transactions]`.
// probe init.nested_10k at 056e920166: 12,164 statements, 57 transactions;
// 1,838 before layerfs-project#544
const SQLITE_NESTED: InitPin = pin(
    "nested_10k",
    [0, 0, 288, 17],
    108000,
    1379418,
    "a68d83d36cfcc6aa",
);
// probe init.flat_10k at 056e920166: 31,881 statements, 60 transactions;
// after I1 21,560; after I2b 2,503; layerfs-project#544 brought it here
const SQLITE_FLAT: InitPin = pin(
    "flat_10k",
    [0, 0, 301, 17],
    118890,
    1380691,
    "a0b8d9600c933c0a",
);

// PostgreSQL: session `[connects, round_trips, statements, transactions]`,
// at 4,200 files since 2026-12-26. At 10,000 files #818 brought the counts
// from [0, 10,955, 10,666, 120] nested and [0, 31,039, 30,700, 144] flat
// (probe at 056e920166) to [0, 209, 281, 34] and [0, 241, 321, 37], which are
// [0, 140, 175, 25] and [0, 158, 202, 28] at 4,200. After #412 (a Save's small
// transactions take one message each) 6 trips and 1 transaction fewer and 6
// statements more, at both sizes. layerfs-project#544 brought them here from
// [0, 134, 182, 24] and [0, 152, 209, 27].
const POSTGRESQL_NESTED: InitPin = pin(
    "nested_4k",
    [0, 45, 55, 12],
    44780,
    578772,
    "0e41f6239def1a7d",
);
const POSTGRESQL_FLAT: InitPin = pin(
    "flat_4k",
    [0, 45, 55, 12],
    49290,
    579343,
    "dec78abd12d1bb72",
);

const fn pin(
    case: &'static str,
    session: rt::Counts,
    logical: u64,
    canonical: u64,
    root: &'static str,
) -> InitPin {
    InitPin {
        case,
        session,
        slack: SLACK,
        logical,
        canonical,
        root,
    }
}

fn one(backend: Backend, pin: InitPin, dirs: usize, per: usize) {
    let mut store = match backend {
        Backend::Sqlite => Store::sqlite(&format!("init-{}", pin.case)),
        Backend::Postgresql => match Store::postgresql(&format!("init_{}", pin.case)) {
            Some(store) => store,
            None => return,
        },
    };
    let measured = rt::init_shape(&mut store, pin.case, &|source| rt::files(source, dirs, per));
    templates(&measured);
    rt::check_init("init_round_trips_10k", backend, &[measured], &[pin]);
}

/// Prints every server statement template of a PostgreSQL Init with its
/// top-level calls (`RT_INIT_TEMPLATE`, printed, not pinned): the per-phase
/// attribution lane I's I3 predictions start from.
fn templates(measured: &rt::InitMeasured) {
    let Some(server) = &measured.outcome.server else {
        return;
    };
    for (top, _, text) in server.templates.iter().filter(|t| t.0 > 0) {
        let text: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let text: String = text.chars().take(160).collect();
        println!("RT_INIT_TEMPLATE {} {top} {text}", measured.case);
    }
}

#[test]
fn sqlite_init_nested_10k() {
    one(Backend::Sqlite, SQLITE_NESTED, 100, 100);
}

#[test]
fn sqlite_init_flat_10k() {
    one(Backend::Sqlite, SQLITE_FLAT, 1, 10_000);
}

#[test]
fn postgresql_init_nested_4k() {
    let _turn = rt::postgresql_turn();
    one(Backend::Postgresql, POSTGRESQL_NESTED, 42, 100);
}

#[test]
fn postgresql_init_flat_4k() {
    let _turn = rt::postgresql_turn();
    one(Backend::Postgresql, POSTGRESQL_FLAT, 1, 4_200);
}
