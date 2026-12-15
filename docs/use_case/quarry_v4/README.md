# Quarry v4: eleven agents build a SQLite-compatible engine inside LayerFS

> **Status:** Research; informative and not a product contract. A dated
> record of one run (2026-12-12) on the LayerFS builds of that day.

Quarry v4 was a multi-agent run. One Claude lead and ten Claude subagents
(nine feature workers and a corpus helper) extended **Strata**, a
SQLite-compatible SQL engine in Rust, from Quarry v3's scope to Quarry v2's
full scope: WAL, triggers, foreign keys, `RETURNING`, `ALTER TABLE`, window
functions, JSON, a cost-based planner with `ANALYZE`, an external sorter,
`VACUUM`, a sqlite3-compatible shell, and, beyond v2, `ATTACH`, `WITHOUT
ROWID` tables and generated columns.

Every agent worked only through the `layerfs` command and the
[`develop-in-layerfs` skill](../../../skills/develop-in-layerfs/SKILL.md).
There was no git worktree and no host checkout: source lived in a LayerFS
project, edits were `layerfs file` calls, and builds and tests ran with
`layerfs workspace exec` in a Docker Sandbox. Quarry v3 had built the
first version of Strata the day before, in the same Store.

Times in this record are UTC, as the logs write them. The run went from
19:08 to 22:04 UTC on 2026-12-11, which was 03:08 to 06:04 on 2026-12-12
local time (UTC+8).

## Contents

| Page | What it covers |
| --- | --- |
| [Workflow](workflow.md) | Setup, coordination of eleven agents on one Store, completion and cleanup, with a timeline |
| [Storage](storage.md) | What the Store holds, what logical, canonical and stored bytes mean, and why 79.3 GB fits in 4.78 GB |
| [Speed](speed.md) | Where the 2 h 56 min went, per-call latency percentiles, and the comparison with Quarry v3 and v2 |
| [Lessons](lessons.md) | What went wrong and right, the LayerFS fixes and skill changes it caused, the shared-build pilot, and what was not measured |

## LayerFS in git terms

| LayerFS | Closest git idea | In this run |
| --- | --- | --- |
| Store | the object database of a repository, here one SQLite file | `qv3`, a SQLite Store on the machine `docker` (Docker on the macOS host) |
| Project | a repository inside the Store | `qv3/strata` (source) and `qv3/strata-target` (cargo `target/` output) |
| Branch | a branch; forking one copies nothing | 104 `v4-*` source Branches and 14 build Branches, all kept |
| Commit | a commit; every `file edit`, `file write` or merge makes one | 1,190 new Commits by v4 agents |
| `main` and publish | the protected default branch; `branch publish` makes a Branch's tree the new `main`, refused if `main` moved since the head the caller names | 30 publishes; 6 refused because `main` had moved |
| Layer | one publication on `main` (ids start with `32`) | the final `main` is Layer `32cff680` |
| Workspace | a mounted working tree; mounting copies nothing | build and check mounts inside the Sandbox |
| Sandbox | a container whose commands see mounted Workspaces | `qv4`: Rust 1.85.1 and sqlite3 3.40.1, on a machine with 14 CPUs and 11.7 GiB |
| caller | the author recorded on every call | the lead `claude_code_da0d3906-…`, workers `<lead>_agent_<name>` |

## Results

The terminal pass ran on `v4-final-verify-1`, a fresh fork of the final
`main` **`32cff680`**, from 21:59:10 to 22:04:21 (lab file
`logs/terminal-pass.txt`, script `final-verify.sh`). Every check passed.

| Check | Result |
| --- | --- |
| `cargo fmt --all --check`, `cargo clippy … -D warnings` | exit 0, exit 0 |
| `cargo test --workspace --locked --no-fail-fast` | **2,783 passed, 0 failed**, 1 ignored, 135 test binaries; at least 4 integration test files in every crate |
| Corpus, release `strata-slt tests/slt` | **3,994 / 3,994** records in 40 files, 625 of them error records (15.6 %); expected results come only from Python's sqlite3 3.40.1, which never runs Strata |
| v4 acceptance `accept4.py all` | **A01 to A16 PASS**, Quarry v2's sixteen checks (A13: TPC-H-like Q1 in 1.9 s; A14: 2,000,000-row sorts spilling 115 to 135 MiB to temp files) |
| v3 acceptance `accept.py all` | **A01 to A12 PASS** |
| Frozen files | all 89 files match `accept/FROZEN.sha256`; its hash equals the copy the lead took at setup-2; v3's 25 corpus files are byte-identical |

A rehearsal on the previous `main` (`3243edba`) gave the same result with
2,782 tests (`logs/rehearsal-1.txt`).

## Headline numbers

| Measure | Value | Where it comes from |
| --- | --- | --- |
| Wall time | **2 h 56 min** (19:08 to 22:04:21) | LEDGER start; terminal pass end |
| Agents | 1 lead + 10 subagents (11 callers) | SPEC-v4 §6, call log |
| LayerFS calls | **8,163** (8,011 to 21:59:10) | call trace, computed; the lead's home-log snapshot |
| Refused calls | 279 (3.4 %) | call trace, computed |
| New Commits by v4 agents | **1,190**: 1,117 source, 73 build output | `commit list --detail` over every Branch, computed |
| Branches | 104 source, 14 build | `branch list`, live |
| Publishes to `main` | 30, plus 6 refused (`main` moved) | call trace |
| Tests | 359 → **2,783** | v3 and v4 terminal passes |
| Corpus | 2,031 records / 25 files → **3,994 / 40** | same |
| Store `qv3` (v3 and v4 together) | **79.3 GB logical in 4.78 GB on disk** (16.6×) | `store get qv3 --with stats` |
| v4's own new data | 46.8 GB logical, 3.97 GB stored; source history 2.4 MB of it | `commit list --detail`, computed |
| LayerFS call latency | median 10 ms for everything but `workspace exec` | call trace, computed |
| Time in `workspace exec` | **7.36 h** over 1,500 calls (cargo builds, tests, gates) | call trace, computed |

## The three questions in short

- **Storage.** Two runs, 1,901 Commits and 197 Branches of a Rust project,
  most of them carrying a full cargo `target/` directory, add up to 79.3 GB
  of trees. The Store file is 4.78 GB. Source history is nearly free (1,117
  v4 source Commits stored 2.4 MB of new data); build output is 99.9 % of
  what v4 stored. See [Storage](storage.md).
- **Workflow.** The lead froze a spec, a corpus and an acceptance harness,
  then nine workers each took a feature, forked a task Branch, built in
  their own build Branch and published to `main` themselves. Coordination
  came down to publish races, publish turns, a few ownership moves and
  conflicts on a handful of shared files. A runtime swap mid-run closed
  every mount and lost no committed work. See [Workflow](workflow.md).
- **Speed.** LayerFS calls took milliseconds: of 7.5 hours of call time,
  7.36 hours were cargo inside `workspace exec`, 7 minutes were
  `workspace commit` of build output (p90 14.6 s), and the other 6,570
  calls took about 3 minutes together. See [Speed](speed.md).

## Sources and method

The run's own records stay in the lab, not in this repository. They are in
the lab folder `drafts/quarry-v4-2026-12-12/`: `REPORT.md` (the lead's
report), `LEDGER.md` (every decision and every message to and from the
parent session), `SPEC.md`, `workers/<name>/` (every brief and report),
`logs/` and the scripts `monitor.sh` and `final-verify.sh`. Quarry v3's are
in `drafts/quarry-v3-2026-12-11/`. This record summarises them; it quotes
numbers, not text.

Numbers marked "computed" were made for this record, read-only:

- **Call trace:** `trace/calls.jsonl` and `calls.1.jsonl` in the LayerFS
  home, one JSON line per call (start time, duration in ms, outcome,
  caller; arguments are redacted to byte counts). Filtered to callers that
  start with the lead's caller. It runs to 22:11:19, so it includes the
  terminal pass and cleanup.
- **Home log:** the lead's `layerfs home log --json --detail` snapshot,
  `logs/homelog-v4.jsonl`, taken at 21:59:10 (8,011 calls). The same
  script run on it reproduces every count and median in the lead's report.
- **Percentiles** are nearest-rank over each call's integer milliseconds.
- **Store and Branch figures** come from `store get qv3 --with
  stats,format`, `project stats`, `branch list` (paged) and `commit list
  --detail` on every Branch, then `commit list --at` on merge parents until
  no Commit was missing (1,901 Commits and Layers; 2 could not be listed).
  No call wrote, mounted or removed anything.
