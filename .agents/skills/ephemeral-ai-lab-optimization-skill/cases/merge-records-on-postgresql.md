# Case: a 76-minute merge on PostgreSQL (December 2026)

Applying the skill turned a "slow SQL query" bug into a data-model fix.
Before the skill, the plan was one query rewrite. With it, the fix should
remove about 99.9% of a large merge's server transactions.

**Status:** the "before" counts are measured. Every "after" figure is
**modelled** from counts and SQL replays: no modified LayerFS has been built,
and the merge issue has not been filed yet. Code links are pinned to
`35bb5a0a`, not to the commit the other pages cite.

## 1. Symptom

`branch merge` of `main` into the dsh `setup` Branch ran **4,583,022 ms
(76 min)** on a PostgreSQL Store. It then refused with a conflict on
`/.git/index`, the only path both sides changed.

- `setup` is `main` plus a committed `node_modules` (70,047 files, 5,530
  folders, 822 MB) and `lib/`, with `/.lww` = `%include .gitignore`.
- `main` had changed 250 paths since the fork.

Synthetic reproduction: one side adds K git-ignored files, the other changes
`README.md`. Wall time, 1 sample each:

| K | SQLite Store | PostgreSQL Store (local Docker, ~1 ms RTT) |
| --- | --- | --- |
| 500 | 0.14 s | 0.24 s |
| 20,000 | 5.4 s | 5.7 s |
| 60,000 | 43.4 s | 1,052 s |
| 120,000 | 106.3 s | not run |

## 2. The shortcut that failed: fix the slow query (micro first)

Sampling `pg_stat_activity` showed one statement dominating: the merge-record
key window, 64 keys at a time. In 30 s, 5,657 windows read 75.9 M rows.
`EXPLAIN` showed `LEFT JOIN … ORDER BY key LIMIT 64` sorting every remaining
record: 43.8 ms and 24,359 rows read per window. SQLite plans the same text as
an ordered primary-key search. A `LATERAL` rewrite ran in 0.32 ms on a fresh
test table, and a bug report proposing it was drafted.

That fix was wrong three ways:

- **It did not fix the real plan.** Temporary tables never get statistics, so
  PostgreSQL still sorted (5.6–11 ms). Only a row-range bound on the primary
  key plans as a 64-row index scan (0.04–0.16 ms).
- **It removed server work, not transactions.** At 40k files the windows took
  12.3 s of server time out of a 241-second merge.
- **It never asked why the records exist** (escalate to macro: cost followed
  one side's change, not the overlap).

## 3. Workflow with the skill

```text
 Shared brief: the case, counts so far, the owner's constraints, the skill's rules
        │
 Isolated setup: throwaway PostgreSQL 17 with pg_stat_statements,
 one LayerFS home and database per agent, a lock for timed runs,
 no edits or builds of the installed LayerFS
        │                                    ┌──────────────────────────────┐
        ├────────────┬────────────┐  ◄─────── │ Owner, mid-run (2 messages): │
        ▼            ▼            ▼          │ judge by transaction count;  │
     macro         micro        place        │ keep working state client-   │
  data model    count every   where state    │ side (spill local, stream)   │
  (why O(one    layer, ops →  lives past     └──────────────────────────────┘
   side)?)      round trips   8 MiB
        └────────────┴────────────┘
        ▼
 Lead: spot-check counts and cited code lines; free wins first,
 trade-offs to the owner with numbers
```

Three subagents, 27–31 min and 74–92 tool calls each.

## 4. Cause sentences (Phase 1, step 2)

- **Macro:** *"The merge phase of the K-file case creates 5 records per new
  file because `merge_inner` hard-codes `decide_from: Side::Ours`, so it walks
  every serial the receiving side changed and rebuilds it into the other
  side's tree; expected about one lookup, since one path changed on both
  sides."* 237,596 records at 60k files. CPU samples (SQLite, 60k): merge
  phase 34,378 (78%) when walking the big side, 4 when walking the small side.
  ([`history/branch.rs`](https://github.com/Ephemeral-AI-Lab/layerfs/blob/35bb5a0a783e9e9c0b73bcb73dfd06db33a101a3/engine/crates/layerfs-store-service/src/history/branch.rs) `merge_inner`)
- **Micro:** *"The merge of 40k files spends 265,876 PostgreSQL transactions
  (≈800,800 round trips) because past `RESIDENT_BYTES` (8 MiB) every record
  operation is its own `Stage` transaction, mostly for one key; expected a few
  thousand at most."* Each transaction is 3 round trips: `BEGIN` + fence, the
  statement, `SELECT 1; COMMIT`.
  ([`storage/merge_records.rs`](https://github.com/Ephemeral-AI-Lab/layerfs/blob/35bb5a0a783e9e9c0b73bcb73dfd06db33a101a3/engine/crates/layerfs-persistence/src/storage/merge_records.rs),
  [`backend/postgresql/merge_records.rs`](https://github.com/Ephemeral-AI-Lab/layerfs/blob/35bb5a0a783e9e9c0b73bcb73dfd06db33a101a3/engine/crates/layerfs-persistence/src/backend/postgresql/merge_records.rs))

| Files | Server transactions | Per file | Merge time |
| --- | --- | --- | --- |
| 1k / 10k / 30k | ≈11 (records resident) | – | 0.33 / 2.8 / 8.9 s |
| 40k | 265,876 (identical in two runs) | 6.6 | 241 s |
| 50k | 424,664 | 8.5 | 421 s |
| 60k | ≈586,000 | 9.8 | 1,052 s |

At 40k: header lookups for one key 171,995 (64.7%, about 96% for absent keys);
absence checks before insert 42,407 (16.0%); other small reads 37,686
(14.2%); key windows 7,060 (2.7%); re-reads of keys just read 4,441 (1.7%);
flushes 2,176 (0.8%). Everything else the merge sends: 974 (837 tree-object
locates, about one per changed folder; Save ≈37; history ≈30).

Replay of the same record workload, server temporary tables vs a local SQLite
file: 25k records 79,140 round trips / 22.8 s vs 0 / 0.54 s; 50k records
158,410 / 47.6 s vs 0 / 1.28 s.

## 5. Designs

| Fix | Phase | Moves | CPU | RAM | Disk | Gives up |
| --- | --- | --- | --- | --- | --- | --- |
| ① Walk the smaller side: pick `decide_from` by which side changed less (count both diffs alternately, stop early) | 1 (macro) | records 237,596 → ≈0 when one side is small | lower; one counting pass ≤ 2× the smaller diff | lower | lower | root id of an identical tree may differ; fix the tie-break when two new folders meet at one name |
| ② Batch tree locates by level, ≤ 256 siblings per statement | 1 (micro) | 837 → ≈4 at 40k | flat | a bounded 256-row window | flat | none known |
| ③ Time-stamp pass reuses its own diff in one sorted co-walk | 1 (micro) | CPU only, ≈80% of that pass | flat | flat (no in-memory set) | flat | none: identical output |
| ④ Records past 8 MiB spill to a private, unnamed local SQLite file, never the server | 2 (owner-approved direction) | every record transaction: 347,115 → ≈1,800 at 45k | lower (24.5 s local merge vs 76.5 s worker CPU) | +2 MiB page cache per spilled merge | client ≈1.25–1.6× live record bytes; server −48.5 MB temp | supersedes the #355 decision "no temp files, no second database" |

Refused: a larger `RESIDENT_BYTES` (moves the cliff, RAM grows with input) and
pipelining the remote jobs (round trips ÷3, transactions stay O(records)).

**Which calls gain.** `branch merge`, `workspace commit` and `branch publish`
all keep working state in `Store::merge_records`, so ④ helps all three.
① helps `branch merge` and `workspace commit` onto a moved head (both use
`merge_roots` and `decide_from`); `branch publish` stamps times and does not
merge.

Server transactions per merge:

| Merge | Today (measured) | ①② free wins (modelled) | + ④ local spill (modelled) |
| --- | --- | --- | --- |
| Synthetic, 40k files on one side | 266,850 transactions | ≈100 | ≈100 |
| dsh `setup` (70,047 files vs 250 paths) | ≈870,000 (estimated from the sampled rate) | ≈100–300 | ≈100–300 |
| Both sides changed ≈40k files | ≈266,000+ | ≈265,000 | ≈100–1,000 |

Wall time per case:

| Case | Today (measured) | Free wins ①②③ (modelled) | + ④ local spill (modelled) | Basis |
| --- | --- | --- | --- | --- |
| **Real dsh merge** (70k vs 250 paths) | **4,583 s** (76 min) | **≈2–5 s** | same | walks 250 paths; the time-stamp pass still visits `setup`'s ≈75k changed entries (with `/.lww`), ≈1.5–2 s after ③; ≈100–300 round trips |
| **Synthetic 60k** (60k vs 1 file), PostgreSQL | **1,052 s** | **≈2–3 s** | same | SQLite profile: whole merge 43.8 s, of which the merge phase is 34.4 s (removed by ①) and stamp lookups 7.0 s (removed by ③); ≈100 round trips |
| **Synthetic 60k**, SQLite | **43 s** | **≈2–3 s** | same | same profile |
| **Both sides big** (≈45k vs 45k, different paths) | **≈310 s** (one side of 45k, measured) | **≈300 s**, no real help | **≈20–25 s** | the record work stays; locally it runs like the SQLite Store run of the same size (24.6 s) |
| `branch publish` of a 70k-file change | not measured (estimated minutes, same record cliff) | about the same | **tens of seconds** | stamping 70k files is inherent; only the spill removes the server round trips |

## 6. Before and after

```text
BEFORE
 branch merge (Ours) · workspace commit (pre-lane: Ours) · branch publish
        │
 merge_roots: walk EVERY serial ours changed (70k files),   stamp_publication
 rebuild each into theirs: 5 records / file                 │
        │  tree reads: 1 query per folder (837 @40k)        │
        ▼                                                   ▼
 MergeRecords (shared): ≤ 8 MiB in memory → 0 server calls
                        > 8 MiB every get / window / guard / flush
                        = 1 Stage transaction = 3 round trips
        │  265,876 txns @40k · ≈870k for the dsh merge
 ═══════ network: remote PostgreSQL, every call waits one RTT ═══════
        ▼
 PostgreSQL pg_temp.merge_record: temp disk on the SERVER,
 no statistics → a sort per 64-key window, shares the writer connection

AFTER (free wins ①②③, trade-off ④)
 branch merge · workspace commit · branch publish
        │
 ① decide_from = the side that changed LESS:              stamp_publication
   walk 250 paths (dsh) / 1 file (synthetic)              (unchanged: follows
 ③ time stamp: one sorted walk of two diffs               the published change)
        │  ② tree reads: 1 query per ≤ 256 sibling folders (837 → ≈4)
        ▼
 MergeRecords (shared): ≤ 8 MiB in memory ← one-sided merges stay here
                        > 8 MiB ④ spill to a LOCAL unnamed SQLite file
                        on the worker's or Sandbox's own disk; gone on crash
        │  record calls to the server: 0
 ═══════ network: batched tree reads + one Save/publish ═══════
        ▼
 PostgreSQL: trees, packs, one Save (≈100 txns per merge, estimated)
```

## 7. Lessons

1. **Macro before micro.** The query rewrite addressed ≈12 s of a 241 s merge;
   asking why the records exist removed them for the common case.
2. **Count, don't time.** Counts repeat exactly (265,876 in both 40k runs) and
   hold across machines: time is count × RTT, so no 1 ms / 5 ms pricing tiers
   were needed, only two sizes just past the threshold.
3. **Re-price a swapped component.** The PostgreSQL engine reused SQLite's call
   shape (64-key windows, a 256 KiB buffer, one transaction per job). On SQLite
   a job is a function call; on a remote server it is three network waits.
4. **Ladder past every threshold, and stop at the first failing rung.** At
   20k files both engines matched; the cliff is between 30k and 40k, where
   records leave memory. 40k (241 s) already showed the cause; the 60k run
   (1,052 s) added nothing, and the 120k PostgreSQL run was stopped before
   its merge began. Under the 5-minute budget, 40k is where to stop and fix.
5. **The owner decides trade-offs and may steer mid-run.** "Client-side
   first" made ④ the direction and overturned an earlier decision.
6. **Check agent reports before relaying them.** Spot-checks of statement
   counts and cited lines held; one agent corrected the lead's earlier
   `LATERAL` claim.
7. **Isolate parallel agents.** Own homes and databases, a throwaway server,
   a lock for timed runs.

## 8. Not yet proven

- No build of ①–④; ④ is shown by a SQL replay with a SQLite Store as stand-in.
- ① needs a differential test of both walk directions on generated trees:
  contents, conflicts, `/.lww` decisions and root ids.
- Times are from the debug build, one sample per size.
- Raw runs, statement logs and replay scripts were not committed.
