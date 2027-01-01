# `commit-head` (`CommitHead.tla`)

Models concurrent writers publishing Commits to one Branch on `src/layerfs` `main` (`325c8815a31d51`).

| TLA+ Action | Rust Code on `main` | Notes |
| --- | --- | --- |
| `Bind` | `engine/crates/layerfs-store-service/src/filesystem/change/run.rs:317` (`bind`), `guard.rs:47` (`since`) | Checks `file --expected`, `--unchanged-since`, and `--create` against the bound head only. |
| `EnterLane` | `engine/crates/layerfs-persistence/src/history/graph/commit.rs:123` (`commit_branch`) | Acquires publication lane and snapshots Branch head + project epoch. |
| `Publish` | `engine/crates/layerfs-persistence/src/history/graph/commit.rs:146-226` (`commit_advance_branch`), `run.rs:153-168` | Enforces `required_head` (`workspace commit --expected`), CAS advance predicate, and line/region merge (`file` calls pass `expected: None`). |
| `Abort` | `engine/crates/layerfs-store-service/src/filesystem/change/run.rs:700` (`close`) | Closes private Workspace without publishing. |

## Abstracted Away

SQLite/PostgreSQL B-tree internals, nested Saves inside one Commit, directory renames, and `.lww` rules.

## Configs

- `CommitHeadSafe.cfg` / `CommitHeadSafe3WBase.cfg` / `CommitHeadSafe3WOpt.cfg`: full safe configs (2W, 3W unoptimized, 3W with `SYMMETRY SymAll` + `CanonicalIdle = TRUE`).
- `CommitHeadSinceRegions.cfg`: documents that disjoint regions merge past `--unchanged-since` (`violates:StrictSamePathRefusal`).
- `CommitHeadFileExpectedWindow.cfg`: documents that `file --expected` checks at bind only (`violates:FileExpectedIsCas`).
- `CommitHeadNoLaneOnly.cfg` / `CommitHeadNoAdvOnly.cfg`: lane and CAS each cover for the other (`pass`).
- `CommitHeadNoLaneNoAdv.cfg`, `CommitHeadUnguardedClobber.cfg` (models an LWW/no-merge path; ordinary unguarded `file` calls on `main` still 3-way merge via `commit_captured_identified` and return `Conflict` on overlap, `run.rs:153-168, 208-235`), `CommitHeadBrokenCreate.cfg`, `CommitHeadBrokenWsExpected.cfg`: mutants (`violates:...`).
- Note: `HeadMonotonic` is a structural sanity invariant (`nextC = head + 1`), `sinceVer` is an audit snapshot, and `file_create` conservatively rejects same-bytes concurrent add.
