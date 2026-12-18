# A real workload profile for the PostgreSQL Store

> **Status:** Research; informative and not a product contract. Measured
> on 2026-12-18 with read-only queries against the LayerFS lab's two
> PostgreSQL Stores (PostgreSQL 17.11, Store schema 6).

This page gives real numbers for the concurrency model in
[layerfs-project#389](https://github.com/Ephemeral-AI-Lab/layerfs-project/issues/389#issuecomment-7825414826).
That model says that a Store's maximum Commit rate is set inside
PostgreSQL by two planes: the object plane (append-only packs and their
locators) and the metadata plane (history rows, ordered per Branch). Every
client machine adds construction capacity of its own, so client CPU and
memory are not the limit. The model states capacity per unit, and a
workload's ceiling is its profile (units per Commit) applied to those
per-unit limits. This page is that profile for one real workload: AI
agents developing LayerFS inside LayerFS.

Times are UTC.

## The two Stores

| | Store `project` | Store `build` |
| --- | --- | --- |
| Holds | LayerFS source: one task Branch per change, `file` edits, merges | Cargo `target/` output: one build of `main` per new `main` |
| Span | 2026-12-12 22:27 to 2026-12-18 00:13 (5.07 days) | 2026-12-13 to 2026-12-17 |
| Commits | 2,403 | 9 |
| Branches with Commits | 241 (of 269) | 5 |
| Callers | 69: 57 `claude_code_*`, 12 `devin_*` (40 root sessions) | 5 |
| Database | 898 MB | 8.08 GB |
| Packs | 9,008 (807 MB) | 33,833 (7.55 GB) |
| Object locators | 159,788 | 1,582,809 |

`project` is the reference workload: many agents, small Commits. `build`
is the contrast: few Commits, each one a large tree of new bytes.

## The profile in the model's units

| Unit (per Commit) | `project` | `build` | Plane |
| --- | --- | --- | --- |
| Commits | 474 a day on average | 2 a day | metadata |
| Ordinals allocated (changed paths) | 273 | 6,212 | metadata and object |
| Locator rows inserted (new objects) | 13 (write counters, last 382 Commits); 66.5 live | 176,000 live | object |
| New stored bytes, p50 / p90 / p99 / max | 672 B / 4.8 KB / 128 KB / 175 MB | p50 623 MB, max 1.03 GB | object |
| New canonical bytes, p50 / p90 / p99 | 27.6 KB / 116 KB / 728 KB | p50 3.3 GB | object |
| New metadata-pack bytes, p50 / p90 / p99 | 455 B / 1.9 KB / 11.4 KB | p50 6.65 MB | object |
| Pack rows inserted | 2.0 (last 382 Commits) | about 3,760 | object |

How the `project` Commits were made:

| `via` | Commits | Share | p50 new stored |
| --- | ---: | ---: | ---: |
| 2, Files (`file write`, `file edit`, `file apply`) | 2,139 | 89.0% | 643 B |
| 1, Workspace (`workspace commit`) | 178 | 7.4% | 19.9 KB |
| 3, Merge (`branch merge`) | 86 | 3.6% | metadata p50 2.6 KB |

Only 9 Commits stored 1 MB or more. Two imports (175 MB and 170 MB) make
up most of the 410 MB stored by all Commits.

## Metadata plane

Rows every `project` Commit wrote, from PostgreSQL's write counters over
the last 382 Commits:

| Row | Per Commit | Kind |
| --- | ---: | --- |
| `history_meta` (one row per Store) | 1.0 update | Store-wide row |
| `store_totals` (one row per Store in schema 6) | 2.05 updates | Store-wide row (T5) |
| `store_policy` (ordinal and pack-id reservations) | 0.91 updates | Store-wide row |
| `scope_allocator` | 3.5 updates | Store-wide row |
| `branch` | 0.95 update | per-Branch row (T4) |
| `inode_value_block` | 2.7 inserts | append |
| `object_location` | 13 inserts | append (T2, T3) |
| `pack` | 2.0 inserts | append (T1) |

Every relation except `pack` takes 56 MB in `project`, about 23 KB per
Commit: 8.3 KB of inode values, 7.4 KB of locators, and 1.2 KB of `commit`
and `commit_lineage` rows.

Ordinals last a long time at this load and not at the model's. `project`
has used 656,247 of 2^32 ordinals (0.015%), 273 per Commit. At that rate
the space lasts about 15.7 million Commits:

| Commit rate | Time to use 2^32 ordinals |
| --- | --- |
| this Store's average (474 a day) | about 91 years |
| this Store's peak hour (485 an hour) | about 3.7 years |
| 100 Commits/s | about 1.8 days |
| 1,000 Commits/s | about 4.4 hours |

`build` uses 6,212 ordinals per Commit, so its space lasts about 691,000
Commits. Pack ids are `bigint` and never run out.

## Object plane

| | `project` | `build` |
| --- | --- | --- |
| Content packs: count, bytes | 6,395, 799 MB | 32,199, 7.48 GB |
| Content pack size p50 / p90 / max | 137 KB / 251 KB / 262 KB | 232 KB / 257 KB / 262 KB |
| Metadata packs: count, bytes | 2,613, 8.0 MB | 1,634, 65 MB |
| Packs under 4 KB | 4,475 of 9,008 | few |
| Objects that are deltas | 29.2% (18.3% of canonical bytes) | 75.2% (76.1% of canonical bytes) |
| Delta chain depth avg / p99 / max | 1.97 / 8 / 16 | 2.09 / 5 / 8 (10% sample) |
| Canonical ÷ stored, content | 2.02× | 4.09× |
| Canonical ÷ stored, metadata | 9.48× | 1.35× |
| Logical ÷ canonical (deduplication) | 724× | 1.9× |
| Locator heap + index per row | 111 B | 130 B |
| Pack TOAST overhead over stored bytes | +2.7% | +2.85% |
| Delta-base ring (8,192 slots) | full, turned over 3.6 times | 76% of one turn |

In `project`, whole files are mostly deltas (58%) and chunks mostly are not
(4%). Source edits are small changes to small files. In `build`, three
quarters of the chunks are deltas: a new build is mostly the old one.

## Time and concurrency

| Window | Busiest | Branches in it |
| --- | ---: | ---: |
| 1 second | 13 Commits | 1 |
| 10 seconds | 23 Commits | 1 |
| 1 minute | 32 Commits | 3 |
| 1 hour | 485 Commits (2026-12-13 06:00) | 13, from 7 callers |
| any 1 second | — | at most 2 |
| any minute | — | at most 4 |

- **Bursts are on one Branch.** 1,204 Commits (55.7%) came within 1 s of
  the previous Commit on the same Branch, 1,195 of them `file` Commits,
  with a median gap of 88 ms. The busiest Branch took 338 Commits in
  2.5 hours.
- **Branches rarely overlap.** When consecutive Commits were on different
  Branches, the median gap was 60 s. 537 of 646 active minutes saw one
  Branch, and none saw more than 4.
- **Bytes are tiny.** The peak Commit hour stored 1.78 MB (0.0005 MB/s);
  the busiest hour by bytes was one 175 MB import (0.049 MB/s).

| Observed peak | Commits/s | Against 60/s (one-Branch figure) | Against 1,828/s (PR 1298, 32 Branches) |
| --- | ---: | ---: | ---: |
| 1 second (one Branch) | 13 | 22% | 1/138 |
| 10 seconds | 2.3 | 1/26 | 1/783 |
| 1 minute | 0.53 | 1/113 | 1/3,375 |
| peak hour | 0.135 | 1/445 | 1/13,361 |
| 5-day average | 0.0055 | 1/10,946 | 1/328,374 |

The 60/s and 1,828/s figures come from the benchmark in
[layerfs#1298](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1298), and
nobody has rerun them.

## Read against the model

- **One Commit at a time per Branch (T4).** A Commit locks its Branch's
  row, checks the head it built on, writes its rows and moves the head; a
  second Commit to that Branch waits. On today's `main` (schema 6) the
  Commit step also holds a Store-wide lane, so Commits are serialized
  across the whole Store; layerfs#1298 narrows this to the Branch row.
  The real one-Branch peak, 13 a second about 80 ms apart, came from one
  agent's back-to-back `file` calls, not from competing writers.
- **The metadata plane carries the load.** 89% of Commits are `file`
  Commits with a median of 643 stored bytes and 13 locator inserts. Each
  one still updates the Store-wide rows (`history_meta`, `store_totals`,
  `store_policy`, `scope_allocator`) and one Branch row. A many-machine
  version of this workload reaches T5 and T6 long before T1.
- **The object plane is lightly loaded for source work.** Deduplication is
  724× and a median Commit stores under 1 KB, so WAL bandwidth (T1) does
  not bind. Build output is the opposite: 623 MB stored per Commit makes T1
  the first limit.
- **Similarity is real.** Almost every source Commit repeats the tree
  before it, and the delta-base ring has turned over 3.6 times in five days.
  Many agents forked from one base would produce the same new object ids
  at the same moment (T3), and the ring would turn over faster under load
  (T8).
- **This history cannot be replayed as a ceiling test.** The real load
  never had more than 4 Branches committing in one minute. A test of the
  Store's ceiling has to scale this profile across many machines and
  Branches, not replay its timing.

## Caveats

- Store `project` was compacted on 2026-12-13 and 2026-12-17, and Branch
  `pr-1196` was removed. Dead objects were dropped and packs rewritten, so
  pack sizes and live row counts describe the compacted Store. 72% of the
  allocated ordinals are live, and 261 history serials have no Commit.
- The per-Commit `new_*` columns are what each Commit recorded when it was
  made. Imports and Layers also store bytes that no Commit records:
  Commits recorded 410 MB, and the Store holds 799 MB of content packs.
- PostgreSQL's write counters cover only the last 382 `project` Commits.
- Store `build` dropped its history before 2026-12-13; nine Commits are too
  few for percentiles.
- `created_ms` is the client's clock at Commit time.
- Ordinal figures assume today's 273 per Commit and no reservations lost
  to crashes, which can leak up to 16,384 each.

## Method

Every query ran with `SET default_transaction_read_only = on` and a
statement timeout; none read `pack.body`. Per-Commit sizes come from
`layerfs.commit` (`logical`, `new_canonical`, `new_stored`,
`new_metadata`, `via`, `created_ms`), and pack and locator figures come
from `layerfs.pack` (`domain`, `length`) and `layerfs.object_location`
(`role`, `canonical_length`, `ancestors`). Physical sizes come from
`pg_total_relation_size` and `pg_indexes_size`, and per-Commit row writes
from `pg_stat_user_tables`. For example, the arrival gaps:

```sql
with g as (
  select created_ms - lag(created_ms) over (order by created_ms, commit_id) as gap
  from layerfs.commit)
select percentile_cont(array[0.5, 0.9, 0.99]) within group (order by gap),
       count(*) filter (where gap < 1000)::float / count(gap)
from g;
```

The profile was made by three read-only subagents (metadata plane, object
plane, timing) and spot-checked against the live Stores.
