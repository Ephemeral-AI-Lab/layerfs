//! #768: the pinned SQL work of one Workspace mount through the Store
//! service, by Branch id and by project and Branch name, on SQLite and on
//! PostgreSQL; and of the Commits and the unmount of one mounted Workspace.
//!
//! Each mount scenario is the first mount on a newly opened Store (`first`),
//! or a second mount on the same Store after the first one closed (`again`).
//! The Commit scenarios run on a third Store open, after one mount: the
//! first and the second Commit of a one-file change, an UpToDate Commit,
//! then the unmount (`BoundWorkspace::close` and the overlay namespace's
//! retirement) and the Store's part of an orderly close (its idle producer
//! handle returning its kept ordinals). They cover the whole Store-service Commit, the pre-lane
//! whiteout read (`materialize_commit`) included; the lane itself is pinned
//! by persistence `postgresql_commit_round_trips.rs`.
//! Counts come from the sessions' own counters (`SqlWork`), split into the
//! writer (with its lane connection), the control reader (session 0) and
//! the Workspace readers:
//!
//! - `connects`: connections opened (PostgreSQL only).
//! - `round_trips`: PostgreSQL client round trips, `BEGIN`/`COMMIT`
//!   batches and statement prepares included (zero on SQLite).
//! - `statements`: on PostgreSQL the statements a body sends, without the
//!   `BEGIN` batch, `COMMIT` or `ROLLBACK`; on SQLite every prepared
//!   statement run, transaction controls included.
//! - `transactions`: explicit transactions begun.
//!
//! The PostgreSQL half needs `LAYERFS_TEST_POSTGRES_URL` and reports
//! NOT_RUN without it. Mount admission is still being reworked (#768), so
//! these pins are expected to move with it; they never loosen a guard.
use layerfs_history::records::CommitOutcome;
use layerfs_history::{
    BranchId, ForkRequest, ForkSource, HistoryCatalog, HistoryCatalogConfig, HistoryName,
    LayerStackId, WorkspaceId,
};
use layerfs_persistence::{
    PersistenceConfig, PostgresHandles, PostgresSelection, SqlWork, SqliteAcquisitionSchema,
    SqliteHandles, SqlitePersistenceProfile, StoreSelection,
};
use layerfs_project::{init, InitRequest};
use layerfs_storage::{ReservationBlocks, Storage, StoragePolicy};
use layerfs_store_service::filesystem::change::mutation::Mutation;
use layerfs_store_service::store::open::open_store_observed;
use layerfs_store_service::store::{BindRequest, BoundWorkspace, CommitOptions, NamedBindRequest};
use layerfs_store_service::{Owner, OwnerConfig, StoreService};
use layerfs_telemetry::timer::Timing;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const BINDING: &[u8] = b"mount-round-trips";
const CURSOR: [u8; 32] = [76; 32];
const PROJECT: &str = "rt";
const BRANCH: &str = "work";

/// One session group's counted work: connects, round trips, statements and
/// transactions.
type Counts = [u64; 4];

/// The pinned counts of one scenario: writer, control reader, Workspace
/// readers.
struct Pin {
    scenario: &'static str,
    writer: Counts,
    control: Counts,
    workspace: Counts,
}

// Before #768's mount change (d3fe2c4506), SQLite read the bound node's
// serial and markers on the control reader (6 statements, 2 transactions)
// and a bind by Branch id read the project name on the writer (3
// statements, 1 transaction). Now both mount kinds touch only the writer
// (admission) and their own reader: the snapshot, then one statement with
// the serial and markers after the intent commits.
// #394 (pool readers lent per request): a repeated mount borrows the pooled
// reader that stayed idle across the unmount, so it skips `open_read_only`
// and its `KeptReads` answer the root's content reads; only the snapshot and
// the removal markers run (6 statements, 2 txs, down from 41 / 4).
const SQLITE: &[Pin] = &[
    Pin {
        scenario: "mount.by_id.first",
        writer: [0, 0, 3, 1],
        control: [0, 0, 0, 0],
        workspace: [0, 0, 46, 4],
    },
    Pin {
        scenario: "mount.by_id.again",
        writer: [0, 0, 3, 1],
        control: [0, 0, 0, 0],
        workspace: [0, 0, 6, 2],
    },
    Pin {
        scenario: "mount.by_name.first",
        writer: [0, 0, 3, 1],
        control: [0, 0, 0, 0],
        workspace: [0, 0, 46, 4],
    },
];

// Before (d3fe2c4506), every first mount opened the control reader (1
// connect, 7 round trips) for the serial and markers (4 round trips once
// open), and a bind by Branch id read the project name on the writer in a
// Read transaction: by id 2 connects, 34 round trips, 17 statements, 3
// transactions; again 17/10/3; by name 2 connects, 30/16/2. The writer's
// admission then takes every advisory key in one statement and registers
// the mount outside the publication lane: 2 round trips and 2 statements
// fewer on the writer than the 12/6 (first) and 8/6 (again) it had after the
// read changes alone.
//
// #768 step A then prepared the mount's statements before the mount: the
// writer's admission and release statements in one flight at Store open
// (`store.open` in the cycle pins: 1 round trip and 1 read transaction
// more), and a Workspace reader's mount statements in one flight when it
// opens. A first mount was writer [0, 10, 4, 1] (its 4 prepares) and reader
// [1, 13, 8, 0] (its connect, light check, 7 statements and 5 prepares);
// now the writer prepares nothing and the reader's 5 prepares are one
// flight in its open (1 round trip, 1 transaction): 23 round trips -> 15.
//
// #768 step B then made a mount two writer messages and nothing on the
// reader: the snapshot (one fenced autocommit statement on the writer), then
// one pipelined message (`BEGIN` batch, the lock statement, the asserting
// insert, `COMMIT`, the markers): writer [0, 2, 6, 1], the flight's five
// requests counted as statements. The reader's empty-query check, snapshot
// and markers ([0, 3, 2, 0] on a repeated mount) are gone: a repeated mount
// is 9 round trips -> 2. A first mount's reader still opens (connect, light
// check, prepare flight) and reads the root's five dependent objects: 15 ->
// 9 (writer 6 -> 2, reader [1, 9, 8, 1] -> [1, 7, 6, 1]).
// #274 WS4B: cold root read fetches locator + bounded whole pack inline
// (`carried_packs`), cutting first mount workspace reads from [1, 7, 6, 1]
// to [1, 6, 5, 1] (-1 round trip, -1 statement).
// #412: a new session prepares what its call sends with its check:
// `mount.by_id.first` 8 to 7, `mount.by_name.first` 8 to 7.
const POSTGRESQL: &[Pin] = &[
    Pin {
        scenario: "mount.by_id.first",
        writer: [0, 2, 6, 1],
        control: [0, 0, 0, 0],
        workspace: [1, 5, 5, 1],
    },
    Pin {
        scenario: "mount.by_id.again",
        writer: [0, 2, 6, 1],
        control: [0, 0, 0, 0],
        workspace: [0, 0, 0, 0],
    },
    Pin {
        scenario: "mount.by_name.first",
        writer: [0, 2, 6, 1],
        control: [0, 0, 0, 0],
        workspace: [1, 5, 5, 1],
    },
];

// layerfs-project#471: a write asks first whether its own label is live, one
// statement more.
// The Commit scenarios, measured by [`commit_scenarios`]. A real Commit's
// whiteout step (`materialize_commit`) reads the bound node's serial and the
// project's markers on the control reader. Before #768's mount change
// (measured on this branch with only `hidden_paths` put back to its
// d3fe2c4506 form, two reads: `node_history_serial`, then `path_removals` in
// a Read transaction) that cost SQLite 6 statements in 2 transactions per
// Commit; now it is one read (3 statements, 1 transaction). The writer and
// the Workspace reader are unchanged by it, and an UpToDate Commit never
// reaches the whiteout step.
//
// #768's Commit cuts then took 6 statements and 2 transactions off each real
// Commit's writer (first 52/11, second 44/9 before): no write transaction
// for a digest window of only small files (BEGIN IMMEDIATE, COMMIT), one
// statement for the Branch, its roots and its project epoch in
// `commit_branch` (three before), and one publication at a Save's finish
// for its last wave and its sealed tail (two before).
//
// #768's stage-1 cuts then took three reads off a real Commit. Validation
// checks the candidate from the objects its construction built, not read
// back through the Workspace reader (5 statements before, on both Commits).
// The whiteout step uses the bound node's markers read at mount, and a
// Commit this Workspace published hides nothing: no control read (3
// statements, 1 transaction before, on both). `logical.known` answers the
// size of the Commit this Workspace published from memory: the second
// Commit's writer drops its Read transaction (38/7 before); the first still
// reads the base Layer's, which the bind snapshot does not carry.
//
// The stage-1 storage cuts then took 7 statements and 1 transaction off the
// second Commit's writer (35/6 before). A finished Save leaves its unused
// pack ids and the first `KEPT_ORDINALS` (128) unused ordinals on the kept
// Storage handle, so the second Commit reserves nothing (`BEGIN IMMEDIATE`,
// `UPDATE … RETURNING`, `COMMIT`) and, its kept prefix covering the block,
// releases no ordinal tail (`UPDATE store_policy`). Its Save also reads the
// base inode leaf's pack and values from what the first Save published
// instead of fetching them back. The first Commit's new handle reserves and
// releases the tail past its kept prefix, as before.
//
// #768 stage 2 then made each Commit over an unmoved head one write
// transaction (`commit_fused.rs`, `layerfs_persistence::Committer`): the
// sealed tail's publication, the binding hints and `commit_branch` in one
// `BEGIN IMMEDIATE`, and no head read before it (its transaction checks the
// bound head). The Save's handle also keeps the inode values its Saves
// read, beside the ones they published, so a base leaf's values are read
// once, not by construction and again by the logical count. Second Commit:
// 28 statements in 5 transactions before, now 16 in 1 (the fused
// transaction); first: 46/9 before, now 35/5 (the new handle's
// reservation, its first reads and the fused transaction).
//
// #768 verification finding 6: the producer handle's kept ordinals go back
// to the Store before every orderly drop, never on a Commit's path. The
// Commits and the unmount (whose handle takes the Store's free idle slot)
// are unchanged; the Store close's release is one publication (`BEGIN
// IMMEDIATE`, the conditional `UPDATE store_policy`, `COMMIT`). Measured
// alternative, not taken: a producer handle that keeps no ordinal (pack ids
// only) sends nothing at close, but its second Commit reserves ordinals
// again: 21 statements in 2 transactions instead of 16 in 1.
//
// #1409 carries the inode pages one Commit read or wrote to its logical count
// and merge, so the first Commit reads one page less: 35 -> 34 statements.
const SQLITE_COMMIT: &[Pin] = &[
    Pin {
        scenario: "commit.first",
        writer: [0, 0, 35, 5],
        control: [0, 0, 0, 0],
        workspace: [0, 0, 0, 0],
    },
    Pin {
        scenario: "commit.second",
        writer: [0, 0, 17, 1],
        control: [0, 0, 0, 0],
        workspace: [0, 0, 0, 0],
    },
    Pin {
        scenario: "commit.up_to_date",
        writer: [0, 0, 3, 1],
        control: [0, 0, 0, 0],
        workspace: [0, 0, 0, 0],
    },
    Pin {
        scenario: "unmount",
        writer: [0, 0, 3, 1],
        control: [0, 0, 0, 0],
        workspace: [0, 0, 0, 0],
    },
    Pin {
        scenario: "close",
        writer: [0, 0, 3, 1],
        control: [0, 0, 0, 0],
        workspace: [0, 0, 0, 0],
    },
];

// On PostgreSQL the mount no longer opens the control reader, so the first
// Commit's whiteout read opens it (1 connect). Measured the same way, the
// two reads were control [1, 7, 3, 1] on the first Commit and [0, 4, 2, 1]
// on the second (a fenced autocommit statement, then a Read transaction:
// `BEGIN` batch, statement, `COMMIT`); the one statement is now 4 and 3
// round trips fewer. The writer's first Commit opens the lane connection.
// The unmount is the owner's release on the writer: `postgresql_gc_sessions`
// pins it at 2 round trips, 8 before #768's admission change. Its two
// statements were prepared here (4 round trips) until #768 step A prepared
// them at Store open. Since #768 step C its delete and unlock are one
// pipelined message: [0, 2, 2, 0] -> [0, 1, 2, 0].
//
// #768's Commit cuts then took 11 round trips off the first Commit's writer
// (65 before) and 10 off the second's (42 before; 40 of them warm): the
// empty digest write (2), the last wave's own publication (4), the probe,
// epoch read and re-read as one statement (2), the lane check in the
// COMMIT round trip (1) and the head check in the lane's BEGIN batch (1).
// The first Commit also prepares the new joined statement once fewer than
// the three it replaces. Ledger and rules: `docs/architecture/engine/store/
// postgresql.md`, "Commit round trips".
//
// The stage-1 cuts (see the SQLite pins) then took the validation read-back
// (5 round trips, 5 statements before, on both Commits) and the whiteout
// read (first [1, 3, 2, 0] with the control reader's connect, second
// [0, 1, 1, 0]) off both Commits, so no Commit here opens the control
// reader; and `logical.known` off the second Commit's writer ([0, 32, 19,
// 4] before: that read was the Commit-row statement's first use on this
// session, a prepare and its execution, so 2 round trips; 1 once warm).
//
// The stage-1 storage cuts then took 5 round trips, 3 statements and 1
// transaction off the second Commit's writer ([0, 30, 18, 4] before): the
// kept handle's id block needs no reservation (`BEGIN` with the lane row,
// `UPDATE store_policy … RETURNING`, `COMMIT`: 3), and construct reads the
// base inode leaf's pack and its values from the bodies and values the first
// Save published (2). The first Commit's handle is new: it reserves and
// reads as before, and its ordinal release, now of the tail past the
// `KEPT_ORDINALS` it keeps, rides in the sealed tail's statement as before.
//
// #768 stage 2 (see the SQLite pins) then sent each Commit over an unmoved
// head as one pipelined message, one transaction and one round trip
// (`backend/postgresql/history/fused.rs`). The second Commit's writer was
// [0, 25, 15, 3]: the base leaf's values read by construction and again by
// the logical count (2), the head read (1), the membership locate (1), the
// sealed tail's publication (6), the hint write (3) and the lane (11), with
// one cold prepare. Now it is the membership locate (1) and the message (1),
// plus one cold prepare (the lineage statement for a Commit with a parent
// is first used here): 2 round trips once warm. The first Commit no longer
// opens the lane connection (connects 1 -> 0; its own transaction locks
// the lane row) and prepares the message's statements once ([1, 54, 23, 5]
// before). The UpToDate Commit's Branch read was then that statement's
// first use on this session (no head read before the lane), so one prepare
// ([0, 2, 1, 0]) until #768 step B: the mount now reads its snapshot with
// the same statement on the writer, prepared at Store open, so the UpToDate
// Commit sends 1 round trip; before stage 2, one prepare:
// [0, 1, 1, 0] before.
//
// #768 verification finding 6 (see the SQLite pins): the Store close's
// release of the idle handle's kept ordinals is one publication (the lane
// row and the rows statement, in one transaction), cold on this session:
// the Commits were fused, so its statements are first prepared here. Measured alternative, not taken: a
// handle that keeps no ordinal sends nothing at close, but its second Commit
// reserves again: [0, 6, 13, 2] instead of [0, 3, 12, 1].
// #274 WS5A: `prepare_mount_writes` pipelines the fused Commit + Save read
// statements in its existing single startup flight (zero extra RTs on
// `store.prepare`), cutting `commit.first` from 23 -> 18 RTs (-5 RTs) and
// `commit.second` from 3 -> 2 RTs (0 cold prepares).
// #1409 (see `SQLITE_COMMIT`): `commit.first` 18 -> 17.
// #412: a new session prepares what its call sends with its check:
// `commit.first` 17 to 15.
// #412: a Save's small transactions take one message each: `commit.first` 15
// to 10, `close` 4 to 1.
const POSTGRESQL_COMMIT: &[Pin] = &[
    Pin {
        scenario: "commit.first",
        writer: [0, 10, 23, 2],
        control: [0, 0, 0, 0],
        workspace: [0, 0, 0, 0],
    },
    Pin {
        scenario: "commit.second",
        writer: [0, 2, 12, 1],
        control: [0, 0, 0, 0],
        workspace: [0, 0, 0, 0],
    },
    Pin {
        scenario: "commit.up_to_date",
        writer: [0, 1, 1, 0],
        control: [0, 0, 0, 0],
        workspace: [0, 0, 0, 0],
    },
    Pin {
        scenario: "unmount",
        writer: [0, 1, 4, 1],
        control: [0, 0, 0, 0],
        workspace: [0, 0, 0, 0],
    },
    Pin {
        scenario: "close",
        // #389: [0, 4, 1, 1].
        writer: [0, 1, 4, 1],
        control: [0, 0, 0, 0],
        workspace: [0, 0, 0, 0],
    },
];

// The per-tool-call shape on one service ([`cycle_scenarios`]), measured
// before #768's mount pipeline: the idle reader opened after readiness
// (`Store::prefill_reader`, SQLite keeps no idle reader), the first mount
// that takes it, a one-file Commit, the unmount, and a mount of the moved
// head. The mount after the Commit does not pay the content-read chain: the
// Commit's install put the new root's objects in the shared object cache, so
// its Workspace reader sends what a repeated mount of an unmoved root sends.
//
// The SQLite open was writer [0, 0, 66, 12] before #776 (58427de3f0): a
// current Store now skips the nine additive migration steps, each its own
// write transaction (BEGIN IMMEDIATE, the probe, COMMIT), after one read
// transaction of three statements (`needs_migration`): 66 - 27 + 3 = 42
// statements, 12 - 9 + 1 = 4 transactions.
const SQLITE_CYCLE: &[Pin] = &[
    Pin {
        scenario: "store.open",
        writer: [0, 0, 41, 4],
        control: [0, 0, 35, 2],
        workspace: [0, 0, 0, 0],
    },
    Pin {
        scenario: "store.prepare",
        writer: [0, 0, 0, 0],
        control: [0, 0, 0, 0],
        workspace: [0, 0, 0, 0],
    },
    Pin {
        scenario: "reader.prefill",
        writer: [0, 0, 0, 0],
        control: [0, 0, 0, 0],
        workspace: [0, 0, 0, 0],
    },
    Pin {
        scenario: "mount.prefilled",
        writer: [0, 0, 3, 1],
        control: [0, 0, 0, 0],
        workspace: [0, 0, 46, 4],
    },
    Pin {
        scenario: "cycle.commit",
        writer: [0, 0, 35, 5],
        control: [0, 0, 0, 0],
        workspace: [0, 0, 0, 0],
    },
    Pin {
        scenario: "cycle.unmount",
        writer: [0, 0, 3, 1],
        control: [0, 0, 0, 0],
        workspace: [0, 0, 0, 0],
    },
    Pin {
        scenario: "mount.after_commit",
        writer: [0, 0, 3, 1],
        control: [0, 0, 0, 0],
        // #394: pooled reader reuse and kept caches, as `mount.by_id.again`.
        workspace: [0, 0, 6, 2],
    },
];

// `store.open` is every session's work from its connect to the opened
// Store; the SQLite control reader opens at start, a PostgreSQL one at its
// first use.
//
// On PostgreSQL, measured before #768 step A: the Store open was writer
// [1, 9, 5, 1]; the prefill the idle reader's connect and its light check
// (reader [1, 1, 1, 0]); the mount that takes it checks it with an empty
// query (1 round trip, no statement), so it sent one round trip more than a
// first mount that opens its own reader, and one statement fewer (the light
// check): writer [0, 10, 4, 1] (the admission's 6 and its 4 prepares),
// reader [0, 13, 7, 0] (the check, 7 statements: the snapshot, the five
// dependent content reads and the markers, and 5 prepares: the three locates
// share one text). The unmount was [0, 4, 2, 0] (its two prepares).
//
// Step A prepares those statements ahead: the Store open adds one flight of
// the writer's admission and release statements, in one read transaction
// whose `search_path` resolves their names ([1, 10, 5, 2]); the prefill adds
// one flight of the reader's mount statements ([1, 2, 1, 1]); the mount and
// the unmount then prepare nothing: 23 round trips -> 14, unmount 4 -> 2.
// The mount after the Commit was a repeated mount: writer 6, reader 3 (the
// empty-query check, the snapshot and the markers), as `mount.by_id.again`.
//
// Step B then put the whole mount on the writer: the snapshot, then the
// admission message with the markers (writer [0, 2, 6, 1]). The prefilled
// first mount's reader no longer checks the idle reader with a round trip
// (a local check, `PostgresStorage::usable`) and reads only the root's five
// objects: 14 -> 7 round trips. The mount after the Commit is 9 -> 2, all
// on the writer, as `mount.by_id.again`.
//
// Step C made the unmount one message (the fenced delete and the
// conditional unlock, pipelined): [0, 2, 2, 0] -> [0, 1, 2, 0].
//
// Review fix: only the daemon prepares the writer's mount statements at its
// open (`OpenedStore::prepare_mounts`, `store.prepare`: one flight, one read
// transaction, [0, 1, 0, 1]); a Store open for an SDK call, an install or
// a restore is back at [1, 9, 5, 1]. The daemon's open plus prepare
// is the [1, 10, 5, 2] of step A.
//
// #776 (9f84e467b6) then deleted the four unreachable in-place migrations a
// writable open probed, each with one autocommit `information_schema`
// statement (its prepare and its execution, 2 round trips, no
// transaction): the Store open is [1, 9, 5, 1] - 4 x [0, 2, 1, 0] =
// [1, 1, 1, 1], the open check alone, and the daemon's open plus prepare
// [1, 2, 1, 2].
// #412: a new session prepares what its call sends with its check:
// `store.prepare` 3 to 2, `reader.prefill` 2 to 1, `cycle.commit` 17 to 15.
// #412: a Save's small transactions take one message each: `cycle.commit` 15
// to 10.
const POSTGRESQL_CYCLE: &[Pin] = &[
    Pin {
        scenario: "store.open",
        writer: [1, 1, 1, 1],
        control: [0, 0, 0, 0],
        workspace: [0, 0, 0, 0],
    },
    // The writer's Commit head read (one prepare flight, #862 follow-up),
    // then the admission peer's connect, backend read and mount prepares.
    Pin {
        scenario: "store.prepare",
        writer: [1, 2, 1, 2],
        control: [0, 0, 0, 0],
        workspace: [0, 0, 0, 0],
    },
    Pin {
        scenario: "reader.prefill",
        writer: [0, 0, 0, 0],
        control: [0, 0, 0, 0],
        workspace: [1, 1, 1, 1],
    },
    // #274 WS4B (-1 RT, -1 stmt) and WS5A (-5 RTs on first Commit).
    Pin {
        scenario: "mount.prefilled",
        writer: [0, 2, 6, 1],
        control: [0, 0, 0, 0],
        workspace: [0, 4, 4, 0],
    },
    Pin {
        scenario: "cycle.commit",
        writer: [0, 10, 23, 2],
        control: [0, 0, 0, 0],
        workspace: [0, 0, 0, 0],
    },
    Pin {
        scenario: "cycle.unmount",
        writer: [0, 1, 4, 1],
        control: [0, 0, 0, 0],
        workspace: [0, 0, 0, 0],
    },
    Pin {
        scenario: "mount.after_commit",
        writer: [0, 2, 6, 1],
        control: [0, 0, 0, 0],
        workspace: [0, 0, 0, 0],
    },
];

/// What one test measures on a Store holding Branch `work`.
type Scenarios = fn(&Path, &dyn Fn() -> StoreSelection, BranchId) -> Vec<Measured>;

#[test]
fn sqlite_mount_counts() {
    check("sqlite", &on_sqlite("sqlite", scenarios), SQLITE);
}

#[test]
fn postgresql_mount_counts() {
    if let Some(measured) = on_postgresql("postgresql", "mount", scenarios) {
        check("postgresql", &measured, POSTGRESQL);
    }
}

#[test]
fn sqlite_commit_counts() {
    let measured = on_sqlite("sqlite-commit", commit_scenarios);
    check("sqlite", &measured, SQLITE_COMMIT);
}

#[test]
fn postgresql_commit_counts() {
    if let Some(measured) = on_postgresql("postgresql-commit", "commit", commit_scenarios) {
        check("postgresql", &measured, POSTGRESQL_COMMIT);
    }
}

#[test]
fn sqlite_cycle_counts() {
    check(
        "sqlite",
        &on_sqlite("sqlite-cycle", cycle_scenarios),
        SQLITE_CYCLE,
    );
}

#[test]
fn postgresql_cycle_counts() {
    if let Some(measured) = on_postgresql("postgresql-cycle", "cycle", cycle_scenarios) {
        check("postgresql", &measured, POSTGRESQL_CYCLE);
    }
}

#[test]
fn sqlite_merge_commit_validates_through_the_reader() {
    check_merge("sqlite", &on_sqlite("sqlite-merge", merge_scenarios));
}

#[test]
fn postgresql_merge_commit_validates_through_the_reader() {
    if let Some(measured) = on_postgresql("postgresql-merge", "merge", merge_scenarios) {
        check_merge("postgresql", &measured);
        // Writer, control and Workspace reader trips, including prepares.
        let trips = |m: &Measured| m.counts.map(|counts| counts[1]);
        assert_eq!(trips(&measured[0]), [52, 4, 4], "commit.merge");
        assert_eq!(trips(&measured[1]), [2, 0, 0], "commit.after_merge");
    }
}

/// Runs `run` on a new sealed SQLite Store.
fn on_sqlite(label: &str, run: Scenarios) -> Vec<Measured> {
    let dir = scratch(label);
    let config = PersistenceConfig::sqlite(dir.join("store.sqlite"))
        .with_sqlite_profile(SqlitePersistenceProfile::Normal)
        .with_sqlite_acquisition(SqliteAcquisitionSchema::Tables);
    let handles =
        SqliteHandles::create(config.clone(), StoragePolicy::frozen_default(), &catalog()).unwrap();
    let storage = Storage::new(handles.storage.clone()).unwrap();
    let branch = initialize(&dir, &storage, &handles.history, &handles.acquisition);
    drop(storage);
    let sealed = handles.seal().unwrap();
    let config = PersistenceConfig::sqlite(&sealed.path)
        .with_sqlite_profile(SqlitePersistenceProfile::Normal);
    let measured = run(&dir, &|| StoreSelection::Sqlite(config.clone()), branch);
    std::fs::remove_dir_all(&dir).unwrap();
    measured
}

/// Runs `run` on a new PostgreSQL Store in its own schema, or reports
/// NOT_RUN without a server.
fn on_postgresql(label: &str, tag: &str, run: Scenarios) -> Option<Vec<Measured>> {
    let Ok(url) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return None;
    };
    let dir = scratch(label);
    let schema = format!("lfs768_{tag}_{}", std::process::id());
    let selection = PostgresSelection::new(&url, &schema);
    let result = std::panic::catch_unwind(|| {
        let handles =
            PostgresHandles::create(&selection, StoragePolicy::frozen_default(), &catalog())
                .unwrap();
        let storage = Storage::new(handles.storage.clone()).unwrap();
        let branch = initialize(&dir, &storage, &handles.history, &handles.acquisition);
        drop(storage);
        drop(handles);
        run(
            &dir,
            &|| StoreSelection::Postgres(selection.clone()),
            branch,
        )
    });
    if let Ok(mut client) = postgres::Client::connect(&url, postgres::NoTls) {
        let _ = client.batch_execute(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"));
    }
    let _ = std::fs::remove_dir_all(&dir);
    match result {
        Ok(measured) => Some(measured),
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

fn scratch(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lfs768-mount-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn catalog() -> HistoryCatalogConfig {
    HistoryCatalogConfig {
        binding_key: BINDING.to_vec(),
        cursor_key: CURSOR,
        incarnation: 1,
    }
}

/// Inits a one-file project and forks Branch `work` from its Layer.
fn initialize(
    dir: &Path,
    storage: &Storage,
    history: &dyn HistoryCatalog,
    acquisition: &dyn layerfs_storage::port::acquisition::Acquisition,
) -> BranchId {
    let source = dir.join("source");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("seed"), b"seed\n").unwrap();
    let initialized = Timing::disabled("init", |timing| {
        init(
            storage,
            history,
            InitRequest {
                source: &source,
                acquisition,
                stack: LayerStackId::from_authority([76; 16]),
                name: HistoryName::new(PROJECT).unwrap(),
                scope_seed: [76; 32],
                deadline: Instant::now() + Duration::from_secs(60),
            },
            timing,
        )
    })
    .0
    .unwrap();
    let branch = BranchId::from_authority([77; 16]);
    history
        .fork(&ForkRequest {
            stack: initialized.stack.id,
            branch,
            name: HistoryName::new(BRANCH).unwrap(),
            source: ForkSource::Layer(initialized.stack.head_layer),
        })
        .unwrap();
    std::fs::remove_dir_all(source).unwrap();
    branch
}

/// One Store open as the daemon opens it, with its overlay owner.
struct Opened {
    service: StoreService,
    owner: Owner,
}
impl Opened {
    /// The daemon's open: the Store, then the writer's mount statements
    /// (`OpenedStore::prepare_mounts`, #768).
    fn open(dir: &Path, selection: StoreSelection, tag: &str) -> Self {
        let opened = Self::open_plain(dir, selection, tag);
        opened.service.opened.prepare_mounts().unwrap();
        opened
    }
    /// The Store open alone, as an SDK call opens it.
    fn open_plain(dir: &Path, selection: StoreSelection, tag: &str) -> Self {
        let opened = open_store_observed(
            selection,
            BINDING,
            CURSOR,
            OwnerConfig::default().namespaces,
            64 * 1024 * 1024,
            ReservationBlocks::default(),
        )
        .unwrap();
        let overlay = dir.join(tag);
        std::fs::create_dir_all(&overlay).unwrap();
        let owner = Owner::start(
            &overlay.join("overlay.sqlite"),
            layerfs_overlay::ProfileConfig::default(),
            OwnerConfig::default(),
        )
        .unwrap();
        let service = StoreService::new(opened, &owner);
        Self { service, owner }
    }
    /// Writer, control reader and Workspace readers (live and retired).
    fn work(&self) -> [SqlWork; 3] {
        let opened = &self.service.opened;
        let writer = opened.session_diagnostics(None).unwrap().unwrap();
        let control = opened
            .session_diagnostics(Some(0))
            .unwrap()
            .unwrap_or_default();
        let mut readers = SqlWork::default();
        for reader in &opened.diagnostics().unwrap().readers {
            readers.accumulate(reader);
        }
        [writer, control, readers.since(&control)]
    }
    fn workspace(n: u8) -> WorkspaceId {
        WorkspaceId::from_authority([n; 32]).unwrap()
    }
    fn by_id(&self, n: u8, branch: BranchId) -> BoundWorkspace {
        self.service
            .store
            .bind(
                self.owner.client(),
                BindRequest {
                    branch,
                    workspace: Self::workspace(n),
                },
            )
            .unwrap()
            .workspace
    }
    fn by_name(&self, n: u8) -> BoundWorkspace {
        self.service
            .store
            .bind_named(
                self.owner.client(),
                NamedBindRequest {
                    workspace: Self::workspace(n),
                    project: PROJECT.to_owned(),
                    branch: BRANCH.to_owned(),
                },
            )
            .unwrap()
            .workspace
    }
    /// One Workspace Commit, as the daemon's `workspace.commit` runs it.
    fn commit(&self, workspace: &BoundWorkspace) -> CommitOutcome {
        let success = workspace
            .commit_captured(&CommitOptions {
                caller: None,
                force: false,
                message: Some("round trips".to_owned()),
                expected: None,
                writeback: false,
            })
            .unwrap_or_else(|failure| panic!("commit: {failure}"));
        success.history.expect("a published Commit")
    }
    fn unmount(&self, workspace: BoundWorkspace) {
        let namespace = workspace.route().namespace();
        workspace.close().unwrap();
        self.owner.client().retire_namespace(namespace).unwrap();
    }
    fn stop(self) {
        drop(self.service);
        self.owner.stop().unwrap();
    }
}

/// One scenario's counted work per session group.
struct Measured {
    scenario: &'static str,
    counts: [Counts; 3],
}

fn counts(work: &SqlWork) -> Counts {
    [
        work.connects,
        work.round_trips,
        work.statements,
        work.transactions,
    ]
}

fn measure<T>(
    opened: &Opened,
    scenario: &'static str,
    out: &mut Vec<Measured>,
    step: impl FnOnce() -> T,
) -> T {
    let before = opened.work();
    let value = step();
    let after = opened.work();
    let mut measured = [[0; 4]; 3];
    for (slot, (after, before)) in measured.iter_mut().zip(after.iter().zip(before.iter())) {
        *slot = counts(&after.since(before));
    }
    out.push(Measured {
        scenario,
        counts: measured,
    });
    value
}

fn scenarios(
    dir: &Path,
    selection: &dyn Fn() -> StoreSelection,
    branch: BranchId,
) -> Vec<Measured> {
    let mut out = Vec::new();
    let opened = Opened::open(dir, selection(), "a");
    let first = measure(&opened, "mount.by_id.first", &mut out, || {
        opened.by_id(1, branch)
    });
    opened.unmount(first);
    let again = measure(&opened, "mount.by_id.again", &mut out, || {
        opened.by_id(2, branch)
    });
    opened.unmount(again);
    opened.stop();

    let opened = Opened::open(dir, selection(), "b");
    let named = measure(&opened, "mount.by_name.first", &mut out, || {
        opened.by_name(3)
    });
    opened.unmount(named);
    opened.stop();
    out
}

/// After one mount by Branch id on a newly opened Store: two Commits of a
/// one-file change, an UpToDate Commit, then the unmount. Each change is
/// written before its measured Commit, outside the count.
fn commit_scenarios(
    dir: &Path,
    selection: &dyn Fn() -> StoreSelection,
    branch: BranchId,
) -> Vec<Measured> {
    let mut out = Vec::new();
    let opened = Opened::open(dir, selection(), "c");
    let workspace = opened.by_id(4, branch);
    for (scenario, path) in [("commit.first", "/one"), ("commit.second", "/two")] {
        let mut change = Mutation::new(&workspace).unwrap();
        change.write(path, b"changed\n", None).unwrap();
        change.finish().unwrap();
        let outcome = measure(&opened, scenario, &mut out, || opened.commit(&workspace));
        assert!(
            matches!(outcome, CommitOutcome::Committed { .. }),
            "{scenario}: {outcome:?}"
        );
    }
    let outcome = measure(&opened, "commit.up_to_date", &mut out, || {
        opened.commit(&workspace)
    });
    assert!(
        matches!(outcome, CommitOutcome::UpToDate { .. }),
        "{outcome:?}"
    );
    measure(&opened, "unmount", &mut out, || opened.unmount(workspace));
    // The Store's part of an orderly close (`StoreService::close`): the idle
    // producer handle, the unmounted Workspace's, returns its kept ordinals.
    measure(&opened, "close", &mut out, || {
        opened.service.store.release_producer()
    });
    opened.stop();
    out
}

/// The per-tool-call shape on one newly opened service: the idle reader
/// opened after readiness, the first mount (it takes that reader), a
/// one-file Commit, the unmount, then a mount of the head the Commit moved.
fn cycle_scenarios(
    dir: &Path,
    selection: &dyn Fn() -> StoreSelection,
    branch: BranchId,
) -> Vec<Measured> {
    let mut out = Vec::new();
    let opened = Opened::open_plain(dir, selection(), "e");
    // The Store open itself, as an SDK call opens it: every session's work
    // since it connected.
    let open = opened.work();
    out.push(Measured {
        scenario: "store.open",
        counts: [counts(&open[0]), counts(&open[1]), counts(&open[2])],
    });
    // What the daemon adds to its open (#768).
    measure(&opened, "store.prepare", &mut out, || {
        opened.service.opened.prepare_mounts().unwrap()
    });
    measure(&opened, "reader.prefill", &mut out, || {
        if let Some(prefilled) = opened.service.store.prefill_reader() {
            prefilled.unwrap();
        }
    });
    let first = measure(&opened, "mount.prefilled", &mut out, || {
        opened.by_id(7, branch)
    });
    let mut change = Mutation::new(&first).unwrap();
    change.write("/cycle", b"cycle\n", None).unwrap();
    change.finish().unwrap();
    let outcome = measure(&opened, "cycle.commit", &mut out, || opened.commit(&first));
    assert!(
        matches!(outcome, CommitOutcome::Committed { .. }),
        "{outcome:?}"
    );
    measure(&opened, "cycle.unmount", &mut out, || opened.unmount(first));
    let moved = measure(&opened, "mount.after_commit", &mut out, || {
        opened.by_id(8, branch)
    });
    let view = Mutation::new(&moved).unwrap();
    assert!(view.optional("/cycle").unwrap().is_some(), "the moved head");
    view.finish().unwrap();
    opened.unmount(moved);
    opened.stop();
    out
}

/// Two Workspaces on Branch `work`: the first Commits `/a`; the second,
/// bound before it, Commits `/b` over the moved head. Its merge builds the
/// root it publishes outside construction, so validation reads that root
/// through the Workspace reader (the fallback for objects construction did
/// not build) and the install still succeeds with both files. The second
/// Workspace's next Commit, over the merge it published, validates from
/// what it built again.
fn merge_scenarios(
    dir: &Path,
    selection: &dyn Fn() -> StoreSelection,
    branch: BranchId,
) -> Vec<Measured> {
    let mut out = Vec::new();
    let opened = Opened::open(dir, selection(), "d");
    let first = opened.by_id(5, branch);
    let second = opened.by_id(6, branch);
    let write = |workspace: &BoundWorkspace, path: &str| {
        let mut change = Mutation::new(workspace).unwrap();
        change.write(path, b"merged\n", None).unwrap();
        change.finish().unwrap();
    };
    let commit = |workspace: &BoundWorkspace| {
        workspace
            .commit_captured(&CommitOptions {
                caller: None,
                force: false,
                message: Some("merge validation".to_owned()),
                expected: None,
                writeback: false,
            })
            .unwrap_or_else(|failure| panic!("commit: {failure}"))
    };
    // #768 stage 2: `(fused Commits, race refusals that went on the
    // separate path)` the Store counted for each Commit.
    let fused = |since: (u64, u64)| {
        let now = opened.service.store.fused_counts();
        (now.0 - since.0, now.1 - since.1)
    };
    write(&first, "/a");
    let start = opened.service.store.fused_counts();
    commit(&first);
    assert_eq!(fused(start), (1, 0), "an unmoved head: one fused Commit");
    write(&second, "/b");
    let start = opened.service.store.fused_counts();
    let merged = measure(&opened, "commit.merge", &mut out, || commit(&second));
    // The second Workspace's bound head moved: its fused attempt is refused
    // as a race, which wrote nothing, and the Commit goes on the separate
    // path exactly once: the head read, the merge before the lane, then the
    // lane and the publication.
    assert_eq!(fused(start), (0, 1), "one race refusal, one fallback");
    assert!(merged.merge.is_some(), "the head moved: a merge runs");
    assert!(
        matches!(merged.history, Some(CommitOutcome::Committed { .. })),
        "{:?}",
        merged.history
    );
    let view = Mutation::new(&second).unwrap();
    for path in ["/a", "/b", "/seed"] {
        assert!(view.optional(path).unwrap().is_some(), "{path} installed");
    }
    // Its base source is released only by `finish`; a held one would keep
    // the next install waiting.
    view.finish().unwrap();
    write(&second, "/c");
    let start = opened.service.store.fused_counts();
    let after = measure(&opened, "commit.after_merge", &mut out, || commit(&second));
    assert_eq!(fused(start), (1, 0), "over its own head: fused again");
    assert!(after.merge.is_none(), "over its own head: no merge");
    assert!(
        matches!(after.history, Some(CommitOutcome::Committed { .. })),
        "{:?}",
        after.history
    );
    opened.unmount(first);
    opened.unmount(second);
    opened.stop();
    out
}

/// The merge's validation read through the Workspace reader; the Commit
/// after it read nothing there.
fn check_merge(backend: &str, measured: &[Measured]) {
    for m in measured {
        println!(
            "MERGE_COUNTS {{\"backend\":\"{backend}\",\"scenario\":\"{}\",\"writer\":{:?},\"control\":{:?},\"workspace\":{:?}}}",
            m.scenario, m.counts[0], m.counts[1], m.counts[2]
        );
    }
    let [merge, after] = measured else {
        panic!("two scenarios");
    };
    assert_eq!(merge.scenario, "commit.merge");
    assert!(
        merge.counts[2][2] > 0,
        "{backend}: the merged root is read back through the Workspace reader"
    );
    assert_eq!(after.scenario, "commit.after_merge");
    assert_eq!(
        after.counts[2],
        [0, 0, 0, 0],
        "{backend}: validated from the built objects"
    );
}

/// Prints every scenario, then compares each with its pin.
fn check(backend: &str, measured: &[Measured], pins: &[Pin]) {
    for m in measured {
        println!(
            "MOUNT_COUNTS {{\"backend\":\"{backend}\",\"scenario\":\"{}\",\"writer\":{:?},\"control\":{:?},\"workspace\":{:?}}}",
            m.scenario, m.counts[0], m.counts[1], m.counts[2]
        );
    }
    assert_eq!(measured.len(), pins.len());
    for (m, pin) in measured.iter().zip(pins) {
        assert_eq!(m.scenario, pin.scenario);
        assert_eq!(
            m.counts,
            [pin.writer, pin.control, pin.workspace],
            "{backend} {}: [writer, control, workspace] x [connects, round_trips, statements, transactions]",
            m.scenario
        );
    }
}

/// #862 item 1 (StoreService end-to-end): while another process holds the
/// PostgreSQL `store_lane` row AND a Commit on this daemon's `Store` is
/// blocked waiting for that lane inside the writer FIFO, a full `Store::bind`
/// (snapshot + `gc_register_writer` + root + whiteout) and unmount on the SAME
/// `Store` must complete promptly via the dedicated admission peer.
#[test]
fn postgresql_bind_and_unmount_do_not_wait_for_same_store_blocked_commit() {
    let Ok(url) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return;
    };
    let dir = scratch("pg-862-fifo");
    let schema = format!("lfs862_fifo_{}", std::process::id());
    let mut selection = PostgresSelection::new(&url, &schema);
    selection.lock_timeout_ms = 4_000;

    let result = std::panic::catch_unwind(|| {
        let handles =
            PostgresHandles::create(&selection, StoragePolicy::frozen_default(), &catalog())
                .unwrap();
        let storage = Storage::new(handles.storage.clone()).unwrap();
        let branch_a = initialize(&dir, &storage, &handles.history, &handles.acquisition);
        drop(storage);
        let snap_a = handles.history.branch_snapshot(branch_a).unwrap().unwrap();
        let branch_b = BranchId::from_authority([78; 16]);
        handles
            .history
            .fork(&ForkRequest {
                stack: snap_a.branch.stack,
                branch: branch_b,
                name: HistoryName::new("second").unwrap(),
                source: ForkSource::Layer(snap_a.branch.base_layer),
            })
            .unwrap();

        let opened = Opened::open(&dir, StoreSelection::Postgres(selection.clone()), "daemon");
        let ws_a = opened.by_id(1, branch_a);
        let mut change = Mutation::new(&ws_a).unwrap();
        change.write("/blocked.txt", b"blocked\n", None).unwrap();
        change.finish().unwrap();

        // External handle `handles` holds PostgreSQL's `store_lane` row.
        let lane = handles.history.publish_lane().expect("hold store_lane");

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let elapsed = std::thread::scope(|scope| {
            let committing = scope.spawn(|| {
                started_tx.send(()).unwrap();
                let outcome = opened.commit(&ws_a);
                let _ = done_tx.send(());
                outcome
            });
            started_rx.recv().unwrap();
            std::thread::sleep(Duration::from_millis(300));
            assert!(
                done_rx.try_recv().is_err(),
                "Commit on ws_a must still be waiting on the held store_lane"
            );

            let started = Instant::now();
            let ws_b = opened.by_id(2, branch_b);
            opened.unmount(ws_b);
            let took = started.elapsed();

            drop(lane);
            let outcome = committing.join().unwrap();
            assert!(
                matches!(outcome, CommitOutcome::Committed { .. }),
                "Commit completed once lane released: {outcome:?}"
            );
            took
        });

        assert!(
            elapsed < Duration::from_millis(2_000),
            "Store::bind + unmount queued behind same-Store Commit writer FIFO: {elapsed:?}"
        );
        opened.unmount(ws_a);
        opened.stop();
        drop(handles);
    });

    if let Ok(mut client) = postgres::Client::connect(&url, postgres::NoTls) {
        let _ = client.batch_execute(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"));
    }
    let _ = std::fs::remove_dir_all(&dir);
    if let Err(payload) = result {
        std::panic::resume_unwind(payload);
    }
}
