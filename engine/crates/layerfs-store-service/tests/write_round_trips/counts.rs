//! #818 write pins (lane W owns this file): the counted SQL work of the SDK
//! write calls `file.write`, `file.edit`, `file.mkdir`, `file.cp`, `file.mv`, `file.rm`
//! and `file.apply`, through the method table on SQLite and on PostgreSQL.
//!
//! `sqlite_write_counts` / `postgresql_write_counts` use the harness's 64 KiB
//! worst-case object cache (`rt::CACHE_BYTES`), while `sqlite_write_sdk_counts`
//! / `postgresql_write_sdk_counts` use production `StoreService`'s 16 MiB cache
//! (`layerfs_store_service::SDK_CACHE_BYTES`). With 64 KiB, directory-mutating
//! writes miss the staged constructed cache (`store.cache.constructed()`) and
//! take the non-fused Commit path (extra PG writer connection on cold calls:
//! writer +28/+18 PG RT cold/warm for non-rm writes, +24/+15 for `rm.*`;
//! SQLite writer +10/+4 statements/tx for non-rm, +8/+3 for `rm.*`; Workspace
//! readers also add 0–4/0–6 PG RT and 0–4/1–13 SQLite statements cold/warm).
//! `write.overwrite` and `edit.2000_lines` are unchanged across all roles.
//! Each call binds a private Workspace,
//! commits once (the fused one-message Commit) and closes it.
//!
//! Setup (not counted): the #818 probe's Store (`fs_call_round_trips.rs`):
//! Init of 10 × 100 files and the rest, Branch `work`, 100 `file.write`
//! Commits. Then, in the probe's order, each case runs on a **new Store
//! open** (`.cold`: first use of every session and statement, and for a
//! create the Store's first serial reservation, `POOL_BLOCK` = 4,096), and
//! the same kind of change at another path once more on that open (`.warm`:
//! steady state; prepares done, serials from the pool). First use and
//! steady state are named apart, as verification.md asks.
//!
//! Counts per role (support `round_trips.rs`): writer (with its lane
//! connection), control reader (session 0: project and Branch lookup, the
//! hidden-path setup), Workspace readers (the private Workspace's reader);
//! each `[connects, round_trips, statements, transactions]`. The PostgreSQL
//! half needs `LAYERFS_TEST_POSTGRES_URL` and reports NOT_RUN without it; it
//! prints the server's top-level calls per case (printed, not pinned).
//! writes.md W0 attributes these trips by phase: the probe's `w0` group
//! (receipts `P0/*-w0.log`, RECORD.md Phase 0a).
//!
//! Relation to the probe's baseline (056e920166 `sqlite.log`, `pg.log`):
//! the probe runs the cases one after another on the open that wrote the
//! history, so its `write.new_file` is the first create of its process
//! (1 connect, 12 prepares) and its other cases are warm. Measured at
//! 3a904ac225 (PostgreSQL trips; SQLite statements):
//!
//! - `cp.file.warm` equals the probe (44); `edit` (23 vs 24), `mkdir` (45 vs
//!   46), `rm.file` (37 vs 39), `apply` (46 vs 44), `overwrite` (24 vs 22)
//!   and `rm.dir` (151 vs 148) are within 3 of `.warm`; `mv.file` is 40 in
//!   the probe and 45 warm here (the probe's `mv` moved the file its `cp`
//!   had just written through the same open). SQLite `.warm` is within 13
//!   statements of the probe except `mv.file` (85 vs 60): it repeats a kind
//!   of change, the probe runs a sequence of different kinds.
//! - The probe's `write.new_file` (66 / 77) is a first create on an open
//!   whose sessions were already warm from the history; `.cold` here (112 /
//!   152) also opens the control and Workspace readers and prepares on
//!   every session, `.warm` (44 / 75) is a second create.
//! - Every `.cold` case pays the control reader's and the Workspace
//!   reader's connects and first prepares (PostgreSQL control [1, 17, 7, 2]
//!   against [0, 10, 6, 2] warm at the baseline).
//!
//! Pins moved by lane W (lanes/W.md has prediction and measurement):
//! - W1: the hidden-path check answers from the bind's kept markers, so the
//!   control reader's marker, serial and base-tree reads go: control
//!   PostgreSQL [1, 17, 7, 2] -> [1, 7, 3, 1] cold, [0, 10, 6, 2] ->
//!   [0, 4, 2, 1] warm; SQLite [0, 0, 14, 4] -> [0, 0, 6, 2].
//! - W2: the private bind finds project and Branch by name with its
//!   snapshot, so the control reader serves no write call: control
//!   [0, 0, 0, 0] on both backends (its cold connect goes too). A cold
//!   Commit on the separate path pays one more writer trip: its `head` read
//!   is now the first use of the by-id snapshot statement (a prepare).
//! - W3: the Store keeps the logical size of the node its Workspaces last
//!   read or published, so every `.warm` case (bound to the Commit its
//!   `.cold` call published on the same open) skips `logical.known`:
//!   writer PostgreSQL -1 trip and statement, SQLite -3 statements and
//!   -1 transaction; `.cold` unchanged (a new Store open).
//! - W5: the recursive remove takes its listed page's kinds in one inode
//!   lookup instead of a stat per child: `rm.dir_100_recursive` Workspace
//!   reader PostgreSQL [1, 123, 121, 1] -> [1, 24, 22, 1] cold and
//!   [0, 109, 109, 0] -> [0, 10, 10, 0] warm; SQLite 169 -> 70 and
//!   116 -> 17 statements.
//! - W6: new case `apply.10_dirs` (a new file in each of ten directories
//!   on seven levels), pinned at the M1 tip as Workspace reader PostgreSQL
//!   [1, 58, 56, 1] cold, [0, 16, 16, 0] warm; SQLite 113 and 27. The
//!   call plans its paths' base reads level by level on PostgreSQL
//!   (-> [1, 34, 32, 1] and [0, 8, 8, 0]; `cp.file.cold` 29 -> 28) and
//!   walks the directories it passes by kind only there. SQLite plans
//!   nothing and keeps the full-stat walk: every SQLite pin is unchanged
//!   (SPEC §3 guardrail; a kind-only walk there cost `write.overwrite` and
//!   `cp.file` cold 2 statements each).
//! - W4: the SDK's first file-changing call prepares the create statements in
//!   one flight (`OpenedStore::prepare_sdk_writes`; the harness does at its
//!   open), and the serial reservation is one message. Every `.cold` writer
//!   pays fewer prepares: -16 trips for a create that reserves serials
//!   (`write.new_file`, `mkdir`, `cp.file`, `apply.10_*`; +2 statements,
//!   the message's simple texts), -11 for `mv.file`, -10 for `rm.*`, -1
//!   for the fused `write.overwrite` and `edit` (the Save's block
//!   allocation). `.warm` and SQLite unchanged.
//! - layerfs PR #866 (#862), not lane W: SQLite's clean Branch mount
//!   registration is one conditional `INSERT` inside `BEGIN`/`COMMIT` (5 -> 3
//!   statements, still one transaction), so every SQLite writer pin is 2
//!   statements lower. On PostgreSQL the owner's release is one pipelined
//!   `READ COMMITTED` transaction (its `BEGIN` batch and `COMMIT` in the
//!   release's flight: +2 statements, +1 transaction, no trip), and the mount
//!   admission runs on a dedicated peer the first bind opens (`.cold`: +1
//!   connect, +1 trip, +1 statement).
//! - layerfs PRs #997 and #999 (957af88bf1, layerfs-project#274, batched and
//!   prepared Store reads), not lane W: the Workspace role's reads take 1
//!   statement less on every `.cold` case on both backends (on PostgreSQL 1
//!   trip less too), except PostgreSQL `apply.10_dirs.cold` and
//!   `rm.dir_100_recursive.cold`, which take 2 statements and 2 trips less;
//!   and 1 of each less on PostgreSQL `cp.file.warm`, `rm.file.warm`,
//!   `rm.dir_100_recursive.warm` and `apply.10_dirs.warm`. Writer and control
//!   pins are unchanged.
//! - layerfs PR #1298 (148ffdd93, layerfs-project#389), not lane W: a
//!   publication takes no lane row. Every PostgreSQL writer pin of a call
//!   that publishes before its Commit is 1 trip and 1 statement lower; the
//!   fused `write.overwrite` and `edit` are unchanged.
//! - layerfs #1409: a Commit's logical count and merge read the inode pages
//!   its Save read or wrote from memory. Every writer pin is lower, none
//!   higher: 1 to 11 statements on SQLite, 1 to 5 trips on PostgreSQL.
//! - layerfs #1433 (layerfs-project#394), not lane W: a Store reader kept
//!   across private binds serves its `KeptReads` instead of reopening its
//!   caches per call. Its PR moved the SQLite `.warm` pins; PostgreSQL's
//!   `.warm` workspace reader moves one round trip and statement lower in
//!   five cases: `write.new_file` [0, 5, 5, 0] -> [0, 4, 4, 0], `cp.file`
//!   [0, 2, 2, 0] -> [0, 1, 1, 0], `apply.10_writes` [0, 2, 2, 0] ->
//!   [0, 1, 1, 0], `rm.dir_100_recursive` [0, 9, 9, 0] -> [0, 8, 8, 0] and
//!   `apply.10_dirs` [0, 7, 7, 0] -> [0, 6, 6, 0]. Cold cases, the other
//!   `.warm` cases and the writer and control roles are unchanged.
//! - layerfs-project#433, not lane W: a Save reads a page of its bases' groups
//!   with the text its other group reads use (`read_groups_classified`), no
//!   longer with that of `read_groups` too. The writer of `overwrite.cold` and
//!   `edit.2000_lines.cold` read groups with both, and now prepares one text
//!   less: one `Parse`, one round trip (35 to 34, 32 to 31). The statements
//!   stay 35: the same four group reads are sent, none is left out.
use crate::rt;

use layerfs_protocol::sdk::SdkValue;
use rt::{branch_arg as branch, path_arg as path, t, Backend, Counts, Measured, Pin, Store};

// layerfs-project#471: a write asks first whether its own label is live, one
// statement more on both engines, in no round trip of its own.
/// SQLite: `[0, 0, statements, transactions]` per role. Baseline,
/// 3a904ac225 (production source identical to 056e920166), then lane W's
/// items (module comment). #394: `.warm` pool-reader statements drop where
/// a pooled reader kept across private binds serves its `KeptReads` instead
/// of reopening its caches per call (cold and writer/control unchanged).
/// - #412: a Save finds the packs and groups that the last one read:
///   statements `apply.10_writes.warm` 53 → 41, `apply.10_dirs.warm` 66 → 52,
///   `write.overwrite.warm` 36 → 29, `mv.file.warm` 50 → 41,
///   `edit.2000_lines.warm` 35 → 29, `cp.file.warm` 46 → 39 and 7 cases more.
/// - #469 Step 5: directory stat no longer derives `subdirs` by scanning child
///   inodes, so cold workspace readers drop `write.new_file.cold` 63 -> 61,
///   `apply.10_writes.cold` 76 -> 71, `rm.dir_100_recursive.cold` 69 -> 64 and
///   `apply.10_dirs.cold` 112 -> 92, while single-path `write.overwrite.cold`
///   (72 -> 74) and `cp.file.cold` (85 -> 87) no longer inherit warmed child
///   inodes from the parent's `subdirs` scan (the same +2 noted under W6).
const SQLITE: &[Pin] = &[
    // probe write.new_file: 77 statements
    pin(
        "write.new_file.cold",
        [0, 0, 68, 12],
        [0, 0, 0, 0],
        [0, 0, 61, 4],
    ),
    pin(
        "write.new_file.warm",
        [0, 0, 33, 7],
        [0, 0, 0, 0],
        [0, 0, 10, 2],
    ),
    // probe write.overwrite: 54
    pin(
        "write.overwrite.cold",
        [0, 0, 53, 7],
        [0, 0, 0, 0],
        [0, 0, 74, 4],
    ),
    pin(
        "write.overwrite.warm",
        [0, 0, 22, 3],
        [0, 0, 0, 0],
        [0, 0, 8, 2],
    ),
    // probe edit.2000_lines: 52
    pin(
        "edit.2000_lines.cold",
        [0, 0, 57, 6],
        [0, 0, 0, 0],
        [0, 0, 69, 4],
    ),
    pin(
        "edit.2000_lines.warm",
        [0, 0, 22, 3],
        [0, 0, 0, 0],
        [0, 0, 8, 2],
    ),
    // probe mkdir: 69
    pin("mkdir.cold", [0, 0, 71, 11], [0, 0, 0, 0], [0, 0, 64, 4]),
    pin("mkdir.warm", [0, 0, 33, 7], [0, 0, 0, 0], [0, 0, 10, 2]),
    // probe cp.file: 64
    pin("cp.file.cold", [0, 0, 67, 11], [0, 0, 0, 0], [0, 0, 87, 4]),
    pin("cp.file.warm", [0, 0, 32, 7], [0, 0, 0, 0], [0, 0, 8, 2]),
    // probe mv.file: 60
    pin("mv.file.cold", [0, 0, 69, 10], [0, 0, 0, 0], [0, 0, 80, 4]),
    pin("mv.file.warm", [0, 0, 32, 7], [0, 0, 0, 0], [0, 0, 10, 2]),
    // probe rm.file: 58
    pin("rm.file.cold", [0, 0, 73, 9], [0, 0, 0, 0], [0, 0, 86, 4]),
    pin("rm.file.warm", [0, 0, 31, 6], [0, 0, 0, 0], [0, 0, 8, 2]),
    // probe apply.10_writes: 74
    pin(
        "apply.10_writes.cold",
        [0, 0, 81, 12],
        [0, 0, 0, 0],
        [0, 0, 71, 4],
    ),
    pin(
        "apply.10_writes.warm",
        [0, 0, 35, 7],
        [0, 0, 0, 0],
        [0, 0, 7, 2],
    ),
    // probe rm.dir_100_recursive: 179
    pin(
        "rm.dir_100_recursive.cold",
        [0, 0, 62, 9],
        [0, 0, 0, 0],
        [0, 0, 64, 4],
    ),
    pin(
        "rm.dir_100_recursive.warm",
        [0, 0, 33, 6],
        [0, 0, 0, 0],
        [0, 0, 14, 2],
    ),
    pin(
        "apply.10_dirs.cold",
        [0, 0, 78, 12],
        [0, 0, 0, 0],
        [0, 0, 92, 4],
    ),
    pin(
        "apply.10_dirs.warm",
        [0, 0, 34, 7],
        [0, 0, 0, 0],
        [0, 0, 19, 2],
    ),
];

/// PostgreSQL: `[connects, round_trips, statements, transactions]` per
/// role. Baseline, 3a904ac225, then lane W's items (module comment).
/// - #412: a Commit's row goes in one message with the read of its parents'
///   lineage: round trips `rm.file.warm` 26 → 25, `cp.file.warm` 27 → 26,
///   `apply.10_writes.warm` 28 → 27, `write.new_file.warm` 30 → 29,
///   `mkdir.warm` 30 → 29, `mv.file.warm` 30 → 29 and 10 cases more.
/// - #412: a Save finds the packs and groups that the last one read: round
///   trips `edit.2000_lines.warm` 10 → 8, `apply.10_dirs.warm` 34 → 29,
///   `rm.file.warm` 25 → 22, `write.overwrite.warm` 9 → 8,
///   `apply.10_writes.warm` 27 → 24, `cp.file.warm` 26 → 24 and 7 cases more.
/// - #412: a new session prepares what its call sends with its check: round
///   trips `edit.2000_lines.cold` 47 → 34, `write.overwrite.cold` 55 → 42,
///   `rm.file.cold` 70 → 67, `rm.dir_100_recursive.cold` 76 → 73,
///   `apply.10_dirs.cold` 92 → 89, `mv.file.cold` 72 → 70 and 4 cases more.
/// - #412: a Save's small transactions take one message each: round trips
///   `write.overwrite.cold` 42 → 37, `write.new_file.cold` 73 → 68,
///   `apply.10_writes.cold` 82 → 77, `edit.2000_lines.cold` 34 → 32,
///   `apply.10_dirs.cold` 89 → 84, `rm.file.cold` 67 → 65 and 4 cases more.
/// - layerfs-project#469: a stat of a directory no longer reads the kinds of
///   its children, as on SQLite above. Workspace reader, trips and statements:
///   `write.new_file.cold` 17 → 15, `apply.10_writes.cold` 22 → 17,
///   `rm.dir_100_recursive.cold` 20 → 17, `apply.10_dirs.cold` 30 → 25;
///   `write.overwrite.cold` 18 → 20 and `cp.file.cold` 25 → 27, where the page
///   of the neighbours whose lengths are asked for was one of those read.
const POSTGRESQL: &[Pin] = &[
    // probe write.new_file: 66 trips (its process's first create)
    pin(
        "write.new_file.cold",
        [2, 51, 47, 8],
        [0, 0, 0, 0],
        [1, 15, 15, 1],
    ),
    pin(
        "write.new_file.warm",
        [0, 23, 23, 5],
        [0, 0, 0, 0],
        [0, 4, 4, 0],
    ),
    // probe write.overwrite: 24
    pin(
        "write.overwrite.cold",
        [1, 19, 38, 5],
        [0, 0, 0, 0],
        [1, 20, 20, 1],
    ),
    pin(
        "write.overwrite.warm",
        [0, 6, 22, 3],
        [0, 0, 0, 0],
        [0, 2, 2, 0],
    ),
    // probe edit.2000_lines: 23
    pin(
        "edit.2000_lines.cold",
        [1, 19, 38, 5],
        [0, 0, 0, 0],
        [1, 13, 13, 1],
    ),
    pin(
        "edit.2000_lines.warm",
        [0, 6, 22, 3],
        [0, 0, 0, 0],
        [0, 2, 2, 0],
    ),
    // probe mkdir: 45
    pin("mkdir.cold", [2, 55, 51, 8], [0, 0, 0, 0], [1, 16, 16, 1]),
    pin("mkdir.warm", [0, 23, 23, 5], [0, 0, 0, 0], [0, 4, 4, 0]),
    // probe cp.file: 44
    pin("cp.file.cold", [2, 52, 48, 8], [0, 0, 0, 0], [1, 27, 27, 1]),
    pin("cp.file.warm", [0, 23, 23, 5], [0, 0, 0, 0], [0, 1, 1, 0]),
    // probe mv.file: 40
    pin("mv.file.cold", [2, 51, 44, 7], [0, 0, 0, 0], [1, 17, 17, 1]),
    pin("mv.file.warm", [0, 23, 23, 5], [0, 0, 0, 0], [0, 4, 4, 0]),
    // probe rm.file: 37
    pin("rm.file.cold", [2, 48, 44, 6], [0, 0, 0, 0], [1, 17, 17, 1]),
    pin("rm.file.warm", [0, 21, 23, 4], [0, 0, 0, 0], [0, 1, 1, 0]),
    // probe apply.10_writes: 46
    pin(
        "apply.10_writes.cold",
        [2, 55, 51, 8],
        [0, 0, 0, 0],
        [1, 17, 17, 1],
    ),
    pin(
        "apply.10_writes.warm",
        [0, 23, 23, 5],
        [0, 0, 0, 0],
        [0, 1, 1, 0],
    ),
    // probe rm.dir_100_recursive: 151
    pin(
        "rm.dir_100_recursive.cold",
        [2, 51, 46, 6],
        [0, 0, 0, 0],
        [1, 17, 17, 1],
    ),
    pin(
        "rm.dir_100_recursive.warm",
        [0, 23, 25, 4],
        [0, 0, 0, 0],
        [0, 8, 8, 0],
    ),
    pin(
        "apply.10_dirs.cold",
        [2, 54, 49, 8],
        [0, 0, 0, 0],
        [1, 25, 25, 1],
    ),
    pin(
        "apply.10_dirs.warm",
        [0, 23, 23, 5],
        [0, 0, 0, 0],
        [0, 6, 6, 0],
    ),
];

const fn pin(case: &'static str, writer: Counts, control: Counts, workspace: Counts) -> Pin {
    Pin {
        case,
        writer,
        control,
        workspace,
    }
}

/// SQLite counts with production `StoreService`'s 16 MiB object cache
/// (`layerfs_store_service::SDK_CACHE_BYTES`).
const SQLITE_SDK: &[Pin] = &[
    pin(
        "write.new_file.cold",
        [0, 0, 58, 8],
        [0, 0, 0, 0],
        [0, 0, 58, 4],
    ),
    pin(
        "write.new_file.warm",
        [0, 0, 23, 3],
        [0, 0, 0, 0],
        [0, 0, 6, 2],
    ),
    pin(
        "write.overwrite.cold",
        [0, 0, 53, 7],
        [0, 0, 0, 0],
        [0, 0, 74, 4],
    ),
    pin(
        "write.overwrite.warm",
        [0, 0, 22, 3],
        [0, 0, 0, 0],
        [0, 0, 8, 2],
    ),
    pin(
        "edit.2000_lines.cold",
        [0, 0, 57, 6],
        [0, 0, 0, 0],
        [0, 0, 69, 4],
    ),
    pin(
        "edit.2000_lines.warm",
        [0, 0, 22, 3],
        [0, 0, 0, 0],
        [0, 0, 8, 2],
    ),
    pin("mkdir.cold", [0, 0, 61, 7], [0, 0, 0, 0], [0, 0, 60, 4]),
    pin("mkdir.warm", [0, 0, 23, 3], [0, 0, 0, 0], [0, 0, 6, 2]),
    pin("cp.file.cold", [0, 0, 57, 7], [0, 0, 0, 0], [0, 0, 87, 4]),
    pin("cp.file.warm", [0, 0, 22, 3], [0, 0, 0, 0], [0, 0, 6, 2]),
    pin("mv.file.cold", [0, 0, 59, 6], [0, 0, 0, 0], [0, 0, 80, 4]),
    pin("mv.file.warm", [0, 0, 22, 3], [0, 0, 0, 0], [0, 0, 6, 2]),
    pin("rm.file.cold", [0, 0, 65, 6], [0, 0, 0, 0], [0, 0, 86, 4]),
    pin("rm.file.warm", [0, 0, 23, 3], [0, 0, 0, 0], [0, 0, 6, 2]),
    pin(
        "apply.10_writes.cold",
        [0, 0, 71, 8],
        [0, 0, 0, 0],
        [0, 0, 68, 4],
    ),
    pin(
        "apply.10_writes.warm",
        [0, 0, 25, 3],
        [0, 0, 0, 0],
        [0, 0, 6, 2],
    ),
    pin(
        "rm.dir_100_recursive.cold",
        [0, 0, 54, 6],
        [0, 0, 0, 0],
        [0, 0, 61, 4],
    ),
    pin(
        "rm.dir_100_recursive.warm",
        [0, 0, 25, 3],
        [0, 0, 0, 0],
        [0, 0, 10, 2],
    ),
    pin(
        "apply.10_dirs.cold",
        [0, 0, 68, 8],
        [0, 0, 0, 0],
        [0, 0, 89, 4],
    ),
    pin(
        "apply.10_dirs.warm",
        [0, 0, 24, 3],
        [0, 0, 0, 0],
        [0, 0, 6, 2],
    ),
];

/// PostgreSQL counts with production `StoreService`'s 16 MiB object cache
/// (`layerfs_store_service::SDK_CACHE_BYTES`).
const POSTGRESQL_SDK: &[Pin] = &[
    pin(
        "write.new_file.cold",
        [1, 23, 46, 6],
        [0, 0, 0, 0],
        [1, 12, 12, 1],
    ),
    pin(
        "write.new_file.warm",
        [0, 5, 22, 3],
        [0, 0, 0, 0],
        [0, 0, 0, 0],
    ),
    pin(
        "write.overwrite.cold",
        [1, 19, 38, 5],
        [0, 0, 0, 0],
        [1, 20, 20, 1],
    ),
    pin(
        "write.overwrite.warm",
        [0, 6, 22, 3],
        [0, 0, 0, 0],
        [0, 2, 2, 0],
    ),
    pin(
        "edit.2000_lines.cold",
        [1, 19, 38, 5],
        [0, 0, 0, 0],
        [1, 13, 13, 1],
    ),
    pin(
        "edit.2000_lines.warm",
        [0, 6, 22, 3],
        [0, 0, 0, 0],
        [0, 2, 2, 0],
    ),
    pin("mkdir.cold", [1, 27, 50, 6], [0, 0, 0, 0], [1, 12, 12, 1]),
    pin("mkdir.warm", [0, 5, 22, 3], [0, 0, 0, 0], [0, 0, 0, 0]),
    pin("cp.file.cold", [1, 24, 47, 6], [0, 0, 0, 0], [1, 27, 27, 1]),
    pin("cp.file.warm", [0, 5, 22, 3], [0, 0, 0, 0], [0, 0, 0, 0]),
    pin("mv.file.cold", [1, 23, 43, 5], [0, 0, 0, 0], [1, 17, 17, 1]),
    pin("mv.file.warm", [0, 5, 22, 3], [0, 0, 0, 0], [0, 0, 0, 0]),
    pin("rm.file.cold", [1, 24, 43, 5], [0, 0, 0, 0], [1, 17, 17, 1]),
    pin("rm.file.warm", [0, 6, 22, 3], [0, 0, 0, 0], [0, 0, 0, 0]),
    pin(
        "apply.10_writes.cold",
        [1, 27, 50, 6],
        [0, 0, 0, 0],
        [1, 14, 14, 1],
    ),
    pin(
        "apply.10_writes.warm",
        [0, 5, 22, 3],
        [0, 0, 0, 0],
        [0, 0, 0, 0],
    ),
    pin(
        "rm.dir_100_recursive.cold",
        [1, 27, 45, 5],
        [0, 0, 0, 0],
        [1, 14, 14, 1],
    ),
    pin(
        "rm.dir_100_recursive.warm",
        [0, 8, 24, 3],
        [0, 0, 0, 0],
        [0, 4, 4, 0],
    ),
    pin(
        "apply.10_dirs.cold",
        [1, 26, 48, 6],
        [0, 0, 0, 0],
        [1, 22, 22, 1],
    ),
    pin(
        "apply.10_dirs.warm",
        [0, 5, 22, 3],
        [0, 0, 0, 0],
        [0, 0, 0, 0],
    ),
];

#[test]
fn sqlite_write_counts() {
    let mut store = Store::sqlite("writes-sqlite");
    let measured = scenarios(&mut store, rt::CACHE_BYTES);
    rt::check("sdk_write_round_trips", Backend::Sqlite, &measured, SQLITE);
}

#[test]
fn postgresql_write_counts() {
    let _turn = rt::postgresql_turn();
    let Some(mut store) = Store::postgresql("writes") else {
        return;
    };
    let measured = scenarios(&mut store, rt::CACHE_BYTES);
    rt::check(
        "sdk_write_round_trips",
        Backend::Postgresql,
        &measured,
        POSTGRESQL,
    );
}

#[test]
fn sqlite_write_sdk_counts() {
    let mut store = Store::sqlite("writes-sdk-sqlite");
    let measured = scenarios(&mut store, layerfs_store_service::SDK_CACHE_BYTES);
    rt::check(
        "sdk_write_round_trips_sdk16m",
        Backend::Sqlite,
        &measured,
        SQLITE_SDK,
    );
}

#[test]
fn postgresql_write_sdk_counts() {
    let _turn = rt::postgresql_turn();
    let Some(mut store) = Store::postgresql("writes_sdk") else {
        return;
    };
    let measured = scenarios(&mut store, layerfs_store_service::SDK_CACHE_BYTES);
    rt::check(
        "sdk_write_round_trips_sdk16m",
        Backend::Postgresql,
        &measured,
        POSTGRESQL_SDK,
    );
}

fn bytes(text: &str) -> (&'static str, SdkValue) {
    ("bytes", SdkValue::Bytes(text.as_bytes().to_vec()))
}

fn apply(dir: &str, prefix: &str) -> Vec<(&'static str, SdkValue)> {
    let changes: Vec<SdkValue> = (0..10)
        .map(|n| {
            SdkValue::map([
                ("op", t("write")),
                ("path", t(&format!("{dir}/{prefix}{n}.txt"))),
                (
                    "bytes",
                    SdkValue::Bytes(format!("{prefix}{n}\n").into_bytes()),
                ),
            ])
        })
        .collect();
    vec![branch(), ("changes", SdkValue::List(changes))]
}

/// Ten new files `name`, one in each of ten directories the earlier cases
/// left in place (#818 W6: an `apply` across directories).
fn apply_dirs(name: &str) -> Vec<(&'static str, SdkValue)> {
    let dirs = [
        "/src/d00",
        "/src/d01",
        "/src/d02",
        "/src/d03",
        "/src/d04",
        "/src/d05",
        "/src/d06",
        "/src/d09",
        "/deep/a/b/c/d/e",
        "/hist",
    ];
    let changes: Vec<SdkValue> = dirs
        .iter()
        .map(|dir| {
            SdkValue::map([
                ("op", t("write")),
                ("path", t(&format!("{dir}/{name}"))),
                ("bytes", SdkValue::Bytes(format!("{dir}\n").into_bytes())),
            ])
        })
        .collect();
    vec![branch(), ("changes", SdkValue::List(changes))]
}

fn scenarios(store: &mut Store, cache_bytes: usize) -> Vec<Measured> {
    rt::probe_store(store);
    let mut out = Vec::new();
    let mut case = |name: &str, method: &str, cold, warm| {
        rt::cold_warm_sized(
            store,
            &mut out,
            name,
            cache_bytes,
            method,
            "Committed",
            cold,
            Some(warm),
        );
    };
    case(
        "write.new_file",
        "file.write",
        vec![branch(), path("/src/d05/new.txt"), bytes("new\n")],
        vec![branch(), path("/src/d05/new2.txt"), bytes("new2\n")],
    );
    case(
        "write.overwrite",
        "file.write",
        vec![branch(), path("/src/d05/f050.txt"), bytes("changed\n")],
        vec![
            branch(),
            path("/src/d05/f050.txt"),
            bytes("changed again\n"),
        ],
    );
    case(
        "edit.2000_lines",
        "file.edit",
        vec![
            branch(),
            path("/text/big.txt"),
            ("oldText", t("line 1000\n")),
            ("newText", t("LINE 1000\n")),
        ],
        vec![
            branch(),
            path("/text/big.txt"),
            ("oldText", t("line 1001\n")),
            ("newText", t("LINE 1001\n")),
        ],
    );
    case(
        "mkdir",
        "file.mkdir",
        vec![branch(), path("/newdir")],
        vec![branch(), path("/newdir2")],
    );
    case(
        "cp.file",
        "file.cp",
        vec![
            branch(),
            ("from", t("/src/d05/f051.txt")),
            ("to", t("/newdir/copy.txt")),
        ],
        vec![
            branch(),
            ("from", t("/src/d05/f052.txt")),
            ("to", t("/newdir/copy2.txt")),
        ],
    );
    case(
        "mv.file",
        "file.mv",
        vec![
            branch(),
            ("from", t("/newdir/copy.txt")),
            ("to", t("/newdir/moved.txt")),
        ],
        vec![
            branch(),
            ("from", t("/newdir/copy2.txt")),
            ("to", t("/newdir/moved2.txt")),
        ],
    );
    case(
        "rm.file",
        "file.rm",
        vec![branch(), path("/newdir/moved.txt")],
        vec![branch(), path("/newdir/moved2.txt")],
    );
    case(
        "apply.10_writes",
        "file.apply",
        apply("/src/d06", "a"),
        apply("/src/d06", "b"),
    );
    case(
        "rm.dir_100_recursive",
        "file.rm",
        vec![
            branch(),
            path("/src/d07"),
            ("recursive", SdkValue::Bool(true)),
        ],
        vec![
            branch(),
            path("/src/d08"),
            ("recursive", SdkValue::Bool(true)),
        ],
    );
    case(
        "apply.10_dirs",
        "file.apply",
        apply_dirs("p.txt"),
        apply_dirs("q.txt"),
    );
    out
}
