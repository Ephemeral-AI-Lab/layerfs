# Detecting slowness: scaling ladders and growth exponents

Use this when you need to find out whether a path is slow, where it is slow, or whether
it will be slow at sizes you have not run, before you optimize anything or accept a
speedup.

**In short:**

- One size tells you nothing about scaling. Run a ladder of sizes and read the growth
  factor between rungs: 1, 10, 100 for the fixed cost, and 1k, 10k, 100k (or more) for
  the scaling.
- Convert each step to an exponent: `k = log(ratio of cost) / log(ratio of size)`.
  k ≈ 0 constant, k ≈ 1 linear, k > 1 superlinear, k ≈ 2 quadratic.
- Judge per-item cost, not totals. Flat per item is linear; rising per item is the
  finding, even when the largest size still fits its budget.
- Count first (statements, round trips, pages, bytes, allocations), time second. Counts
  give exact exponents from one sample; time on a shared machine does not.
- Every rung must sit above every cache and size threshold on the path, and a slope
  that changes between rungs means a threshold was crossed.
- Ladder every dimension that grows, one at a time, and check that dimensions that
  should not matter don't.
- Never shrink the ladder or raise a timeout to make the top rung fit. A rung that
  times out is reported as a timeout, with the trend it continues.

## Find where the time goes first

Before scaling, find the slow part.

1. **Split by phase.** Time each phase of the operation separately (LayerFS: mount,
   command, Commit, unmount) and work on the dominant one.
2. **Compare with a reference arm** that does the same work without your layer: the raw
   filesystem, a passthrough, the plain database query. Judge your layer against the
   closest honest reference. LayerFS compares the product with a FUSE passthrough arm
   and with native: the gap to passthrough is LayerFS's own cost, while the gap from
   passthrough to native is what every FUSE filesystem pays for the kernel crossing.
3. **Form amplification ratios** at each boundary: requests per syscall, statements per
   request, round trips per item, bytes read per byte changed. A ratio far above the
   reference's names the layer to fix ([micro-optimizations.md](../improve/micro-optimizations.md)).
4. **Then ladder the suspect** to see how its cost grows.

## Instrument first

You cannot ladder what you cannot count. Before changing behaviour, make sure every
boundary on the path reports its work, and land any missing counters as their own
commit with zero behaviour change: it becomes the baseline arm.

**What to count at each boundary:**

| Boundary | Count | Common instruments |
| --- | --- | --- |
| Caller → your code | calls, wall time per phase | your own spans; one per phase, never summed when nested |
| Your code → kernel | syscalls, kernel requests by type | `strace -c` on the reference arm; filesystem request counters |
| Your code → database | statements, rows visited, VM steps, round trips, connects | SQLite `sqlite3_trace_v2` / `sqlite3_stmt_status`; PostgreSQL `pg_stat_statements` plus a client-side round-trip counter |
| Queues and locks | wait time against service time, peak queued | per-class `queue_wait` and `service` counters |
| Storage | bytes read and written, objects fetched | `/proc/<pid>/io`, the storage layer's own counters |
| CPU | where cycles go | a sampling profiler and a flame graph (`perf`) |
| Memory | peak and retained resident memory, split by kind | `VmHWM` / `VmRSS` in `/proc/<pid>/status`, `smaps_rollup` |

**Rules for instruments:**

- Use the instruments that already exist before adding new ones, and say when a
  profiler is unavailable rather than guessing from elapsed time.
- Label instrumentation overhead, and keep heavy tracing (statement logging) out of
  the timed arm; it inflates the counts it measures.
- Server-side totals are not round trips: a pipelined flight is many statements in one
  trip, and server time says nothing about the client's waiting. One LayerFS `blame`
  call ran ~13,005 statements for 428 ms of server time while the client spent
  ~5.08 s (92%) waiting (measured, one sample).
- A count test that asserts work, not time, is the cheapest regression guard you will
  ever write.

**Read the symptom, then pick where to look:**

| What you see | Likely cause |
| --- | --- |
| The work is fast, the call is slow | Fixed cost per call: setup, connection, mount, first page |
| More lower-level requests than the reference arm | Request amplification at that boundary |
| Same requests, many jobs or statements each | Per-request overhead |
| Counts normal, wait counters high | Queueing or contention ([concurrency-and-contention.md](../improve/concurrency-and-contention.md)) |
| Few statements, many rows or VM steps each | Query shape: scans, missing index, offset paging |
| Slow only on first touch | Cold reads: judge cold, never credit a warm cache |
| Server time small, wall time large | Sequential waits ([carried-assumptions.md](carried-assumptions.md)) |
| Fine alone, slow beside another instance | Contention or a shared budget |
| Per-unit work rises as size grows | Scaling: run the ladder below before anything else |

LayerFS keeps this as a table of ratios with "normal" values per boundary (requests per
syscall, jobs per request, statements per job, wait against service) in its
[optimization handbook](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/general/optimization-handbook.md) §3–§4.

## The ladder

**Two ranges, two questions.**

| Range | Example | What it tells you |
| --- | --- | --- |
| Tiny: 1, 10, 100 | files, rows, commits | Fixed cost per call (setup, connection, mount, first page) and per-item cost before any cache fills |
| Realistic: 1k, 10k, 100k (1M if users reach it) | files in a tree, entries in a directory, bytes in a file | The growth order where users live, across caches and thresholds |

Tiny rungs are dominated by fixed cost, so their ratios look flat (k ≈ 0) even for a
quadratic algorithm. Use them to measure the fixed cost, not the order. Use the realistic
rungs for the order, and subtract the fixed cost before reading per-item numbers:

```text
marginal per-item cost between rungs = (cost(n2) - cost(n1)) / (n2 - n1)
```

**Spacing.** Decades (×10) give big, readable ratios; add an intermediate rung (×3, for
example 10k, 30k, 100k) so a threshold between decades cannot hide, and so two ratios
can be compared. Doublings (1×, 2×, 4×) work for counters that are exact.

**Place rungs around every threshold.** List every cache size, batch size, page size and
per-path switch on the code path (a 4,096-entry cache, a 512-child directory switch).
Put rungs below and above each. A per-item loop that only starts past a threshold is
invisible on rungs that all sit under it.

## Reading the growth

`k = log(cost(n2) / cost(n1)) / log(n2 / n1)`

| Order | Per 2× | Per 3.33× (30k → 100k) | Per 10× | k | Verdict |
| --- | --- | --- | --- | --- | --- |
| O(1) | 1.0 | 1.0 | 1.0 | 0 | Good |
| O(log n) | ≈ 1.1 | ≈ 1.1 | ≈ 1.2–1.3 | ≈ 0.1 | Good |
| O(n) | 2.0 | 3.33 | 10 | 1 | Good if the size is the output or the input the call must touch |
| O(n log n) | ≈ 2.1 | ≈ 3.7 | ≈ 12–13 | ≈ 1.1 | Fine for sorting or indexed work |
| O(n^1.3) | ≈ 2.5 | ≈ 4.8 | ≈ 20 | 1.3 | Superlinear: a finding, not a pass |
| O(n²) | 4.0 | ≈ 11 | 100 | 2 | Reject |
| O(n³) | 8.0 | ≈ 37 | 1,000 | 3 | Reject |

How to use it:

- **Per-item view.** Divide cost by n at each rung. Linear is flat; n log n rises
  slowly; anything that rises by 1.3× or more per rung is superlinear.
- **Compare successive steps.** If k is 1.0 from 1k to 10k and 1.6 from 10k to 100k,
  something switched on between them: a cache overflowed or a threshold was crossed.
- **Time exponents are noisy; count exponents are not.** Use counters for the verdict,
  time for the user-facing number. A time exponent from single samples is a lead to
  confirm with counts, not a verdict.
- **Linear is not automatically fine.** O(n) in work the call should not touch (the
  whole tree for a one-file change) is a design problem: see
  [macro-design.md](../improve/macro-design.md).

## Which dimensions to ladder

Vary one dimension, hold the rest. The usual suspects:

| Dimension | Ladder | Expect |
| --- | --- | --- |
| Item count (files, rows, entries) | 1k, 10k, 100k | ≤ linear in items the call touches |
| Shape: flat vs nested | 100k in 1 directory vs 100k in 1,000 directories | Similar cost; a big gap names a per-directory or per-child path |
| Item size (file bytes) | 1 MiB, 100 MiB, 1 GiB | Linear in bytes read; constant for a fixed edit |
| Depth | 1, 8, 64 levels | ≤ linear in depth |
| History (commits, versions) | 10, 100, 1,000 | Constant or log for reads of the latest state |
| Position (page number, offset) | first, middle, last page | The same per page |
| Call number (cost across time) | call 2 vs call 10 vs call 100 | The same per call; growth with past calls is quadratic in total |
| Concurrency (instances) | 1, 4, 16 | Per-instance cost flat until a real resource saturates |
| Latency (remote database) | +0, +1, +10 ms | Added time ≈ round trips × delay |

**Dimensions that should not matter.** A fixed change on a bigger base, the latest read
on a longer history, the last page against the first: their ladders must be flat. They
are where hidden O(N) work shows up.

**Memory and disk get a ladder too.** Peak RSS should be flat across item count when
work is windowed; if RSS grows 10× per decade, memory is O(N) and will meet a machine
limit. Stored bytes should grow with the data, with a constant overhead per item.

## Protocol

1. **Write the ladder before running it**: sizes, shapes, the dimension varied, the
   counters, the cache state, the timeout. Do not add or drop rungs after seeing results.
2. **Cold, one sample per rung**, cache state declared and enforced the same way at every
   rung ([honest-measurement.md](../prove/honest-measurement.md)).
3. **Record counters and time at every rung**, and peak RSS and stored bytes.
4. **Compute ratios, exponents and per-item cost** for every step, not only end to end.
5. **Verdict:** constant or linear in the touched data passes; superlinear is a finding
   to fix or report, even if every rung fits its budget; a timeout is a failure reported
   with the trend.
6. **Pin the shape** in a test that asserts a count at two sizes and the ratio between
   them, so the order cannot regress silently.

## Examples from LayerFS

**A threshold between rungs.** Project initialization (audit of round trips, one sample
each):

| Case | Round trips |
| --- | ---: |
| 1k files in 10 directories | 286 |
| 1k files in 1 directory | 2,246 |
| 10k files in 100 directories | 10,953 |
| 10k files in 1 directory | 31,041 |

Ten times the files gave 38 times the trips (k ≈ 1.6). Two per-file loops switched on
only past a 512-child directory and a 4,096-entry cache, so rungs under 1k looked fine,
and at 10k files the one-directory shape cost 2.8× the nested one
([count above every threshold](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/measurement/count-round-trips-above-every-threshold.md)).

**Quadratic by counts, fixed to linear.** Merge-base selection over 8, 16 and 32
candidates issued 333, 1,165 and 4,365 statements: ×3.5 and ×3.7 per doubling,
quadratic. A single multi-source walk gave 123, 235 and 459: ×1.9 and ×2.0, linear. A
test now asserts linear growth
([PR #1018](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1018)).

**Superlinear inside the budget.** A 10k / 30k / 100k ladder for reading every small file
(one cold sample per rung) gave per-file costs of 191 / 175 / 253 µs on SQLite: 1.45×
per file from 30k to 100k, about n^1.31. `git status` on PostgreSQL gave 212 / 260 /
356 µs, about n^1.26. The other two cases stayed flat. Both rising rows fit the owner's
45 s budget, yet they were recorded as superlinear and moved to a follow-up issue rather
than passed. The budget itself was granted on the condition that cost per item stays
flat (layerfs-project#288).

**Cost by position.** Grepping one 100 MB file in 20 pages took 71.2 s on PostgreSQL at
+10 ms latency, with the last page alone at 6.2 s: each page rescanned from the start,
so total work was pages × file size. Resuming by key cut it to 18.6 s and made the
first and last pages cost the same, 50 and 49 statements
(layerfs-project#336,
[PR #1044](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1044)).

**A dimension that should not matter.** A 40-byte change in a large file, from 8 MiB to
1 GiB (128× larger), read 4 → 7 tree pages and wrote 5 → 9 (*modelled*): logarithmic
in file size, as a counted tree should be ([macro-design.md](../improve/macro-design.md)).

## Don't

- Don't report one size, or sizes that all fit under the caches.
- Don't read the order from tiny rungs, where fixed cost hides it.
- Don't average away a rising per-item cost or call it noise without counts.
- Don't drop the top rung, shrink it, or raise its timeout after results.
- Don't accept "fits the budget" as "scales": a superlinear case that fits today fails
  at the next size.

## Checklist

- [ ] Counters at every boundary, landed before any behaviour change
- [ ] Dominant phase found; compared against the closest honest reference arm
- [ ] Ladder written first: tiny rungs for fixed cost, realistic rungs for the order
- [ ] Rungs placed below and above every cache and threshold; flat and nested shapes
- [ ] One dimension varied at a time; dimensions that should not matter checked
- [ ] Counters, time, peak RSS and stored bytes at every rung, cold, one sample each
- [ ] Ratios, exponents and per-item (marginal) cost computed per step
- [ ] Superlinear steps reported as findings; timeouts reported with the trend
- [ ] Shape pinned by a count test at two sizes

## Sources

- [Optimization handbook](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/general/optimization-handbook.md) (growing
  dimensions, doubling test);
  [count above every threshold](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/measurement/count-round-trips-above-every-threshold.md);
  [round trips follow depth](https://github.com/Ephemeral-AI-Lab/layerfs/blob/03bf420c395a68d52d17d14d13ba7a3a001c8365/docs/lesson/store-access/round-trips-follow-depth.md).
- layerfs-project#287,
  layerfs-project#288,
  layerfs-project#336;
  [PR #1018](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1018),
  [PR #1044](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1044).
- Related: [micro-optimizations.md](../improve/micro-optimizations.md),
  [honest-measurement.md](../prove/honest-measurement.md),
  [hidden-constraints.md](../prove/hidden-constraints.md) (run past every constant).
