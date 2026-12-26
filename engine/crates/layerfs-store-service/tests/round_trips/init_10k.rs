//! #818 Init pins at 10k files (lane I owns this file with
//! `init_round_trips.rs`, which states the method): Namespace Init into a
//! new Store, exactly as the #818 probe's `init.nested_10k` and
//! `init.flat_10k` cases, on SQLite and on PostgreSQL. Two sizes above every
//! threshold: 10k files is past the shared locator cache
//! (`READ_OBJECT_LIMIT` = 4,096), the 512-entry wide-directory placement
//! and the 4,096-row write windows.
//!
//! - `nested_10k`: 100 directories of 100 files;
//! - `flat_10k`: one directory of 10,000 files.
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
//! **Source path.** Every case Inits from a folder whose absolute path is
//! [`SOURCE_BYTES`] long, wherever the test runs (#1384). Init's write
//! windows are bounded in bytes (`WRITE_WINDOW_BYTES`, 1 MiB) and each
//! working row holds the file's absolute host path, so where 10,000 rows
//! split into windows moves with the path's length. On SQLite each window
//! goes out in fixed 32-row statements, so a window whose row count is not a
//! multiple of 32 adds one partial statement to each of the three window
//! statements (`put/entries.sql`, `put/host_file.sql`,
//! `write/entry_dependencies.sql`). From the bare temporary
//! folder, the same build measured 1,834, 1,837 or 1,840 statements for
//! `nested_10k` and 2,497, 2,502 or 2,507 for `flat_10k`, with the length of
//! `TMPDIR` and of the process id. That was the macOS/Linux difference the
//! pins kept until #1384 (macOS's temporary folder is longer: a Linux
//! `TMPDIR` as long as macOS's measured the macOS pins, 1,837 and 2,502).
//!
//! Each PostgreSQL case took 9–17 s in the test profile at baseline (6–13 s
//! after I1); the two run one after the other under the binary's PostgreSQL
//! turn.
use crate::rt;

use rt::{Backend, InitMeasured, InitPin, Store};
use std::path::Path;

/// Allowed difference on round trips and statements (see the module doc).
const SLACK: u64 = 0;
/// Bytes of the absolute path of the folder every case Inits from (see the
/// module doc): room for a temporary folder of up to about 80 bytes.
const SOURCE_BYTES: usize = 128;

// The baseline rows in the comments are the 056e920166 probe rows
// (`receipts/056e920166/*.log`); the pins are after #818 I1.

// SQLite: session `[0, 0, statements, transactions]`.
// probe init.nested_10k at 056e920166: 12,164 statements, 57 transactions;
// from the bare temporary folder 1,837 (macOS) / 1,834 (Linux) until #1384;
// from the 128-byte source path 1,837 on Linux at every `TMPDIR` length
const SQLITE_NESTED: InitPin = pin(
    "nested_10k",
    [0, 0, 1837, 57],
    108000,
    1379418,
    "a68d83d36cfcc6aa",
);
// probe init.flat_10k at 056e920166: 31,881 statements, 60 transactions;
// after I1 21,560; after I2b (314 placement windows of up to 32 children,
// three statements each) 2,502 (macOS) / 2,497 (Linux) from the bare
// temporary folder until #1384; from the 128-byte source path 2,502 on Linux
// at every `TMPDIR` length
const SQLITE_FLAT: InitPin = pin(
    "flat_10k",
    [0, 0, 2502, 60],
    118890,
    1380691,
    "a0b8d9600c933c0a",
);

// PostgreSQL: session `[connects, round_trips, statements, transactions]`.
// probe init.nested_10k at 056e920166 (`pg.log`): [0, 10,955, 10,666, 120];
// after I1 [0, 624, 335, 120]; after I3a (87 read units, each one fenced
// statement instead of a transaction with an owner select and one or two
// reads) [0, 339, 226, 33]; after I3c (8 Save publications, each one
// fenced flight; 6 carry packs) [0, 303, 250, 33]; after I3b part C (3
// root units and 5 removal jobs, each one fenced flight) [0, 245, 271, 33];
// after I3b part A (5 `put_entries` units, each one flight per wait plus
// the closing flight) [0, 215, 286, 33]; after #818 W4 merged on top (the
// serial reservation one pipelined message: -6 trips, +1 statement)
// [0, 209, 287, 33]; after layerfs PR #866 (#862:
// the Init intent's owner release one pipelined transaction, its BEGIN and
// COMMIT in the same flight: +2 statements, +1 transaction) [0, 209, 289, 34]; after #389 (no lane
// row) [0, 209, 281, 34]
// after #412 (a Save's small transactions take one message each)
// [0, 203, 287, 33]
const POSTGRESQL_NESTED: InitPin = pin(
    "nested_10k",
    [0, 203, 287, 33],
    108000,
    1379418,
    "a68d83d36cfcc6aa",
);
// probe init.flat_10k at 056e920166 (`pg.log`): [0, 31,039, 30,700, 144];
// after I1 [0, 20,720, 20,381, 144]; after I2a (three placement units, each
// one dependency check and one placement statement) [0, 726, 387, 144];
// after I3a (108 read units, each one fenced statement) [0, 378, 257, 36];
// after I3c (8 Save publications in fenced flights) [0, 342, 281, 36];
// after I3b part C (root units and removal jobs in fenced flights)
// [0, 284, 302, 36]; after I3b part A (5 `put_entries` and 3
// `place_children` units over one flight per wait) [0, 247, 326, 36]; after
// #818 W4 merged on top (reservation one pipelined message) [0, 241, 327, 36];
// after layerfs PR #866 (the owner release one pipelined transaction:
// +2 statements, +1 transaction) [0, 241, 329, 37]; after #389 (no lane row)
// [0, 241, 321, 37]
// after #412 (a Save's small transactions take one message each)
// [0, 235, 327, 36]
const POSTGRESQL_FLAT: InitPin = pin(
    "flat_10k",
    [0, 235, 327, 36],
    118890,
    1380691,
    "a0b8d9600c933c0a",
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
    let measured = init_fixed(&mut store, pin.case, &|source| rt::files(source, dirs, per));
    templates(&measured);
    rt::check_init("init_round_trips_10k", backend, &[measured], &[pin]);
}

/// As `rt::init_shape`, from a source folder whose absolute path is
/// [`SOURCE_BYTES`] long: its name is padded with `_` to what the temporary
/// folder and the process id leave.
fn init_fixed(store: &mut Store, case: &'static str, build: &dyn Fn(&Path)) -> InitMeasured {
    let name = format!("source-{case}");
    let short = store.dir.join(&name).as_os_str().len();
    assert!(
        short <= SOURCE_BYTES,
        "the source folder {:?} is longer than {SOURCE_BYTES} bytes: use a shorter TMPDIR",
        store.dir.join(&name)
    );
    let source = store
        .dir
        .join(format!("{name}{}", "_".repeat(SOURCE_BYTES - short)));
    build(&source);
    rt::freeze_times(&source);
    let outcome = store.init(&source, &mut |_, _| {});
    InitMeasured { case, outcome }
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
fn postgresql_init_nested_10k() {
    let _turn = rt::postgresql_turn();
    one(Backend::Postgresql, POSTGRESQL_NESTED, 100, 100);
}

#[test]
fn postgresql_init_flat_10k() {
    let _turn = rt::postgresql_turn();
    one(Backend::Postgresql, POSTGRESQL_FLAT, 1, 10_000);
}
