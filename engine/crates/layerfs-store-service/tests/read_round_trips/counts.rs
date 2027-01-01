//! #818 read pins (lane RH owns this file): the counted SQL work of the SDK
//! read calls `file.stat`, `file.read`, `file.list`, `file.glob`, `file.grep`
//! and `project.stats`, through the method table on SQLite and on PostgreSQL
//! (with the harness's 64 KiB worst-case `CanonicalCache`; see below).
//!
//! Setup (not counted): the #818 probe's Store (`fs_call_round_trips.rs`):
//! Init of 10 × 100 files, a depth-7 file and a 2,000-line file, Branch
//! `work`, 100 `file.write` Commits. Then each case runs on a **new Store
//! open** (`.cold`: every session connects and prepares at first use, no
//! object cached), and the same call once more on that open (`.warm`: what a
//! repeated call costs with this harness's 64 KiB worst-case object cache —
//! production `StoreService` uses `SDK_CACHE_BYTES` = 16 MiB, measured
//! identical on all 30 cases here — and the sessions'
//! prepared statements). Last, one `project.hide_path` puts a marker on
//! the project, and four `hidden.*` cases run cold with markers present,
//! so a skipped walk cannot hide a regression.
//!
//! Counts per role (support `round_trips.rs`): writer, control reader
//! (session 0, which serves every SDK read), Workspace readers; each
//! `[connects, round_trips, statements, transactions]`. The PostgreSQL half
//! needs `LAYERFS_TEST_POSTGRES_URL` and reports NOT_RUN without it; it also
//! prints the server's top-level `pg_stat_statements` calls per case
//! (`RT_COUNTS ... "server"`), a cross-check that is printed, not pinned.
//!
//! Relation to the probe's baseline (056e920166 receipts `sqlite.log`,
//! `pg.log`): the probe runs every read case one after another on the Store
//! open that wrote the history, so its numbers are neither cold nor warm
//! here. Measured at 3a904ac225:
//!
//! - `.warm` equals the probe's row for `stat.root`, `read.small_depth3`,
//!   `read.lines_100_200`, `list.root`, `glob.dir_100` and
//!   `grep.one_file_dir`, on both backends (PostgreSQL 18, 38, 30, 18, 30,
//!   23 trips; SQLite 39, 83, 66, 39, 66, 49 statements).
//! - The probe's `stat.depth3` (PostgreSQL 50, its 3 prepares; SQLite 95)
//!   was its first read after the writes and paid the upper levels' reads;
//!   `stat.depth7` (73 / 152), `read.2000_lines` (32 / 68), `list.dir_100`
//!   (33 / 69) and `glob.tree` (23 / 44) also ran with less cached than a
//!   repeat finds (`.warm`: 65, 30, 31, 20; 144, 66, 67, 41). `grep.tree_1k`
//!   (78 / 131) is half as much warm (38 / 77): the repeat finds the tree's
//!   directory objects in the object cache.
//! - `.cold` adds the control reader's first use on the new open (PostgreSQL:
//!   its connect and the prepare of each statement it runs, 17 to 29 trips
//!   above `.warm`; SQLite: 8 to 20 statements) and an empty object cache;
//!   `grep.tree_1k` is 73 trips (79 statements) above its warm repeat.
//!
//! A lane that changes these counts updates the case's numbers and says why
//! in the comment above the table, as `mount_round_trips.rs` does.
use crate::rt;

use layerfs_protocol::sdk::SdkValue;
use rt::{branch_arg as branch, path_arg as path, t, Backend, Counts, Measured, Pin, Store};

const NONE: Counts = [0, 0, 0, 0];

/// SQLite: `[0, 0, statements, transactions]` per role. Baseline,
/// 3a904ac225 (production source identical to 056e920166); the `probe`
/// comments keep the baseline row.
///
/// - #818 R2 (dedupe, both backends): the resolve reads the Commit row once
///   (ownership and root), the node's serial and the markers are one read,
///   and `at` is built from the kept record: 3 reads fewer, each a
///   transaction of 3 statements here (−9 statements, −3 transactions);
///   `hidden.stat.removed` −2 reads (a refusal builds no `at`).
/// - #818 R3 (dedupe): one path walk per call, through the call's caches
///   and memo; the hidden-path check's walk on the bare reader is gone. The
///   walk that stays finds this tree's pages in the call's cache, so every
///   case's count no longer grows with depth here (`stat` 22 to 23
///   statements warm at depths 0 to 7); markers are looked up through the
///   same memo (`hidden.list.dir_100` −67).
/// - #818 R4: the root's tree opens through the call's caches, and file
///   lengths read through them: −1 statement on every case (the root's
///   page, read once). PostgreSQL unchanged.
/// - #287 E2: a listing's hidden count looks up the hiding direct-child
///   markers' bindings only and reads no hidden child's inode, so
///   `hidden.list.dir_100` −2 statements (the inode leaf's read).
/// - #412: a read finds the caches the last call left: statements
///   `grep.tree_1k.warm` 59 → 15, `read.small_depth3.warm` 23 → 15,
///   `list.dir_100.warm` 23 → 15, `glob.tree.warm` 23 → 15,
///   `stat.depth3.warm` 22 → 15, `stat.depth7.warm` 22 → 15 and 7 cases more.
/// - layerfs-project#461: a grep reads its files in the order their packs hold
///   them, one lookup for all: `grep.tree_1k.cold` 138 → 92 and
///   `grep.one_file_dir.cold` 33 → 32 statements. It reads past the caches the
///   last call left, so the same grep again asks the Store for its small
///   files: `grep.tree_1k.warm` 15 → 36, `grep.one_file_dir.warm` 15 → 16.
const SQLITE: &[Pin] = &[
    // probe stat.root: 39 statements
    pin("stat.root.cold", NONE, [0, 0, 29, 5], NONE),
    pin("stat.root.warm", NONE, [0, 0, 15, 5], NONE),
    // probe stat.depth3: 95
    pin("stat.depth3.cold", NONE, [0, 0, 35, 5], NONE),
    pin("stat.depth3.warm", NONE, [0, 0, 15, 5], NONE),
    // probe stat.depth7: 152
    pin("stat.depth7.cold", NONE, [0, 0, 39, 5], NONE),
    pin("stat.depth7.warm", NONE, [0, 0, 15, 5], NONE),
    // probe read.small_depth3: 83
    pin("read.small_depth3.cold", NONE, [0, 0, 36, 5], NONE),
    pin("read.small_depth3.warm", NONE, [0, 0, 15, 5], NONE),
    // probe read.2000_lines: 68
    pin("read.2000_lines.cold", NONE, [0, 0, 33, 5], NONE),
    pin("read.2000_lines.warm", NONE, [0, 0, 15, 5], NONE),
    // probe read.lines_100_200: 66
    pin("read.lines_100_200.cold", NONE, [0, 0, 33, 5], NONE),
    pin("read.lines_100_200.warm", NONE, [0, 0, 15, 5], NONE),
    // probe list.root: 39
    pin("list.root.cold", NONE, [0, 0, 30, 5], NONE),
    pin("list.root.warm", NONE, [0, 0, 15, 5], NONE),
    // probe list.dir_100: 69
    pin("list.dir_100.cold", NONE, [0, 0, 36, 5], NONE),
    pin("list.dir_100.warm", NONE, [0, 0, 15, 5], NONE),
    // probe glob.dir_100: 66
    pin("glob.dir_100.cold", NONE, [0, 0, 34, 5], NONE),
    pin("glob.dir_100.warm", NONE, [0, 0, 15, 5], NONE),
    // probe glob.tree: 44
    pin("glob.tree.cold", NONE, [0, 0, 43, 5], NONE),
    pin("glob.tree.warm", NONE, [0, 0, 15, 5], NONE),
    // probe grep.one_file_dir: 49
    pin("grep.one_file_dir.cold", NONE, [0, 0, 32, 5], NONE),
    pin("grep.one_file_dir.warm", NONE, [0, 0, 16, 5], NONE),
    // probe grep.tree_1k: 131
    pin("grep.tree_1k.cold", NONE, [0, 0, 92, 5], NONE),
    pin("grep.tree_1k.warm", NONE, [0, 0, 36, 5], NONE),
    // #1303: `project.stats` of the whole tree (not in the probe), the
    // level walk; #549 Phase 1 (H071/H074): -9 statements, -3 transactions.
    pin("stats.tree.cold", NONE, [0, 0, 51, 9], NONE),
    pin("stats.tree.warm", NONE, [0, 0, 28, 9], NONE),
    // Markers present (one `project.hide_path` of /src/d09/f099.txt).
    pin("hidden.stat.depth3.cold", NONE, [0, 0, 35, 5], NONE),
    pin("hidden.list.dir_100.cold", NONE, [0, 0, 34, 5], NONE),
    pin("hidden.stat.removed.cold", NONE, [0, 0, 31, 4], NONE),
    pin("hidden.stats.tree.cold", NONE, [0, 0, 52, 9], NONE),
];

/// PostgreSQL: `[connects, round_trips, statements, transactions]` per
/// role. Baseline, 3a904ac225; the `probe` comments keep the baseline row.
///
/// - #818 R1: the Branch-by-name and marker reads are one fenced statement
///   each, no read transaction: every case −4 round trips and −2
///   transactions (3 trips each before, 1 after); statements unchanged.
/// - #818 R2: 3 reads fewer (see SQLITE), −3 round trips warm
///   (`stat.root` 14 → 11); cold −4, the two statements the merged read
///   replaces costing one prepare less; `hidden.stat.removed` −3 cold.
/// - #818 R3: the hidden-path walk on the bare reader is gone: −3 at the
///   root and −7 per component, cold and warm (`stat.root` 11 → 8,
///   `stat.depth3` 30 → 9, `stat.depth7` 58 → 9 warm); `grep.tree_1k` −3;
///   `hidden.list.dir_100` −28 (its marker lookup through the memo too).
/// - #818 R5: the project, Branch, Commit, serial with markers and recorded
///   Branch reads are one context statement: −4 round trips and statements
///   warm (`stat.root` 8 → 4); cold −8, four prepares fewer too;
///   `hidden.stat.removed` −6 cold (it reads no recorded Branch).
/// - #818 R6 (batch): `file.grep` and `file.glob` take folder pages of up to
///   256 names and `file.grep` windows of up to 256 files, roots in demands of
///   at most 256 and the existing 4 MiB (byte bounds unchanged):
///   `grep.tree_1k` cold 92 → 62, warm 24 → 15; the globs and
///   `grep.one_file_dir` unchanged. SQLite unchanged.
/// - #997 (layerfs-project#274): a cold read locates its chains through
///   the joined query that carries the pack bodies with the locators
///   (`locate_with_packs`), so one pack-range read fewer: every `.cold`
///   case −1 statement. The joined statement's own prepare takes the round
///   trip the range read cost: round trips unchanged. `.warm` unchanged.
/// - #287 E2: the hidden count reads no hidden child's inode (see SQLITE):
///   `hidden.list.dir_100` −2 round trips, −2 statements.
/// - #412: a read finds the caches the last call left: round trips
///   `grep.tree_1k.warm` 15 → 1, `read.small_depth3.warm` 6 → 1,
///   `list.dir_100.warm` 6 → 1, `glob.tree.warm` 6 → 1, `stat.depth3.warm` 5
///   → 1, `stat.depth7.warm` 5 → 1 and 7 cases more.
/// - #412: a search reads the folders it comes to next together: round trips
///   `grep.tree_1k.cold` 62 → 33, `glob.tree.cold` 30 → 27.
/// - #412: a grep reads its files as it comes to them: round trips
///   `grep.tree_1k.cold` 33 → 32.
/// - #412: a search counts the names of the folders it reads together before
///   it lists them, so all ten go together: round trips `grep.tree_1k.cold`
///   32 → 30, `glob.tree.cold` 27 → 25.
/// - #549 Phase 1 (H062/H071/H074): pre-preparing the extra call statements
///   in the open flight adds 1 transaction on `.cold` and saves 5-8 RTTs
///   everywhere; `list.dir_100.cold` drops 2 statements and `stats.tree` drops 3.
const POSTGRESQL: &[Pin] = &[
    // probe stat.root: 18 trips
    pin("stat.root.cold", NONE, [1, 11, 10, 1], NONE),
    pin("stat.root.warm", NONE, [0, 1, 1, 0], NONE),
    // probe stat.depth3: 50
    pin("stat.depth3.cold", NONE, [1, 17, 16, 1], NONE),
    pin("stat.depth3.warm", NONE, [0, 1, 1, 0], NONE),
    // probe stat.depth7: 73
    pin("stat.depth7.cold", NONE, [1, 21, 20, 1], NONE),
    pin("stat.depth7.warm", NONE, [0, 1, 1, 0], NONE),
    // probe read.small_depth3: 38
    pin("read.small_depth3.cold", NONE, [1, 18, 17, 1], NONE),
    pin("read.small_depth3.warm", NONE, [0, 1, 1, 0], NONE),
    // probe read.2000_lines: 32
    pin("read.2000_lines.cold", NONE, [1, 15, 14, 1], NONE),
    pin("read.2000_lines.warm", NONE, [0, 1, 1, 0], NONE),
    // probe read.lines_100_200: 30
    pin("read.lines_100_200.cold", NONE, [1, 15, 14, 1], NONE),
    pin("read.lines_100_200.warm", NONE, [0, 1, 1, 0], NONE),
    // probe list.root: 18
    pin("list.root.cold", NONE, [1, 12, 11, 1], NONE),
    pin("list.root.warm", NONE, [0, 1, 1, 0], NONE),
    // probe list.dir_100: 33
    pin("list.dir_100.cold", NONE, [1, 16, 15, 1], NONE),
    pin("list.dir_100.warm", NONE, [0, 1, 1, 0], NONE),
    // probe glob.dir_100: 30
    pin("glob.dir_100.cold", NONE, [1, 16, 15, 1], NONE),
    pin("glob.dir_100.warm", NONE, [0, 1, 1, 0], NONE),
    // probe glob.tree: 23
    pin("glob.tree.cold", NONE, [1, 20, 19, 1], NONE),
    pin("glob.tree.warm", NONE, [0, 1, 1, 0], NONE),
    // probe grep.one_file_dir: 23
    pin("grep.one_file_dir.cold", NONE, [1, 15, 14, 1], NONE),
    pin("grep.one_file_dir.warm", NONE, [0, 1, 1, 0], NONE),
    // probe grep.tree_1k: 78
    pin("grep.tree_1k.cold", NONE, [1, 25, 24, 1], NONE),
    pin("grep.tree_1k.warm", NONE, [0, 1, 1, 0], NONE),
    // #1303: `project.stats` of the whole tree (not in the probe), the
    // level walk; #549 Phase 1 (H062/H071/H074): -8 RTTs / -3 stmts cold, -3 warm.
    pin("stats.tree.cold", NONE, [1, 34, 27, 1], NONE),
    pin("stats.tree.warm", NONE, [0, 10, 10, 0], NONE),
    // Markers present.
    pin("hidden.stat.depth3.cold", NONE, [1, 17, 16, 1], NONE),
    pin("hidden.list.dir_100.cold", NONE, [1, 16, 15, 1], NONE),
    pin("hidden.stat.removed.cold", NONE, [1, 16, 15, 1], NONE),
    pin("hidden.stats.tree.cold", NONE, [1, 35, 28, 1], NONE),
];

const fn pin(case: &'static str, writer: Counts, control: Counts, workspace: Counts) -> Pin {
    Pin {
        case,
        writer,
        control,
        workspace,
    }
}

#[test]
fn sqlite_read_counts() {
    let mut store = Store::sqlite("reads-sqlite");
    let measured = scenarios(&mut store);
    rt::check("sdk_read_round_trips", Backend::Sqlite, &measured, SQLITE);
}

#[test]
fn postgresql_read_counts() {
    let _turn = rt::postgresql_turn();
    let Some(mut store) = Store::postgresql("reads") else {
        return;
    };
    let measured = scenarios(&mut store);
    rt::check(
        "sdk_read_round_trips",
        Backend::Postgresql,
        &measured,
        POSTGRESQL,
    );
}

fn scenarios(store: &mut Store) -> Vec<Measured> {
    rt::probe_store(store);
    let mut out = Vec::new();
    let mut case = |name: &str, method: &str, fields: Vec<(&'static str, SdkValue)>| {
        rt::cold_warm(
            store,
            &mut out,
            name,
            method,
            "ok",
            fields.clone(),
            Some(fields),
        );
    };
    case("stat.root", "file.stat", vec![branch(), path("/")]);
    case(
        "stat.depth3",
        "file.stat",
        vec![branch(), path("/src/d05/f050.txt")],
    );
    case(
        "stat.depth7",
        "file.stat",
        vec![branch(), path("/deep/a/b/c/d/e/leaf.txt")],
    );
    case(
        "read.small_depth3",
        "file.read",
        vec![branch(), path("/src/d05/f050.txt")],
    );
    case(
        "read.2000_lines",
        "file.read",
        vec![branch(), path("/text/big.txt")],
    );
    case(
        "read.lines_100_200",
        "file.read",
        vec![
            branch(),
            path("/text/big.txt"),
            ("startLine", SdkValue::Int(100)),
            ("endLine", SdkValue::Int(200)),
        ],
    );
    case("list.root", "file.list", vec![branch(), path("/")]);
    case(
        "list.dir_100",
        "file.list",
        vec![branch(), path("/src/d05"), ("pageSize", SdkValue::Int(100))],
    );
    case(
        "glob.dir_100",
        "file.glob",
        vec![branch(), path("/src/d05"), ("pattern", t("f0*"))],
    );
    case(
        "glob.tree",
        "file.glob",
        vec![branch(), path("/"), ("pattern", t("*"))],
    );
    case(
        "grep.one_file_dir",
        "file.grep",
        vec![branch(), path("/text"), ("pattern", t("needle"))],
    );
    case(
        "grep.tree_1k",
        "file.grep",
        vec![branch(), path("/"), ("pattern", t("needle"))],
    );
    case("stats.tree", "project.stats", vec![branch(), path("/")]);

    // A marker on the project (not counted), then reads with it present.
    let opened = store.open("remove");
    let removed = opened
        .call("project.hide_path", vec![path("/src/d09/f099.txt")])
        .unwrap();
    assert_eq!(removed.get_text("kind"), Some("Removed"));
    opened.stop();
    rt::cold_warm(
        store,
        &mut out,
        "hidden.stat.depth3",
        "file.stat",
        "ok",
        vec![branch(), path("/src/d05/f050.txt")],
        None,
    );
    rt::cold_warm(
        store,
        &mut out,
        "hidden.list.dir_100",
        "file.list",
        "ok",
        vec![branch(), path("/src/d09"), ("pageSize", SdkValue::Int(100))],
        None,
    );
    rt::cold_warm(
        store,
        &mut out,
        "hidden.stat.removed",
        "file.stat",
        "refused Removed",
        vec![branch(), path("/src/d09/f099.txt")],
        None,
    );
    rt::cold_warm(
        store,
        &mut out,
        "hidden.stats.tree",
        "project.stats",
        "ok",
        vec![branch(), path("/")],
        None,
    );
    out
}
